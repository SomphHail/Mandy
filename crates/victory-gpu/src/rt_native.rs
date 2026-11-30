//! Mandy's native ray tracing, step 1 (`VICTORY_RT_NATIVE=1`; off unless
//! asked): the title's bottom-level acceleration structures built a second
//! time on the host's own ray-tracing hardware, from the same triangles.
//!
//! Why: with the title's ray tracing on (its structure builder running as 53
//! translated compute programs, its rays walking the structures node by node
//! in translated code), an RTX 3060 made 5.8 fps at 3840x2160 drawn at
//! 2560x1440, the card 98% busy (run 2026-11-30 11:21). The card's own RT
//! cores did nothing. Step 2 is the rays: the translator's node walk replaced
//! by the host's ray queries over these structures. This step is what they
//! will trace against, and it adds card work until step 2 uses it.
//!
//! The builder's batched call (`crate::dxr`) carries the standard DXR build
//! descriptions: for a bottom level, triangle geometries with the title's
//! addresses of vertex, index and transform buffers. At the call they are
//! read from title memory (the title may reuse that memory right after);
//! where the list's calls are translated (`crate::list::external`) each
//! address becomes its host copy's (brought up to date as a draw's buffers
//! are), and `BuildRaytracingAccelerationStructure` records the host build
//! into the same list, in the title's order. One host structure is kept per
//! title destination, made anew when it no longer fits.
//!
//! Left out for now (counted): top levels (their instance descriptions may be
//! written by the card), procedural boxes, vertex formats the host's DXR does
//! not take, and any geometry whose buffers have no host copy.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

use crate::dxr::{ELEMENT_BYTES, Element, Geometry};
use crate::object::This;

pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VICTORY_RT_NATIVE").is_some_and(|v| v == "1");
        if on {
            tracing::info!("the title's bottom-level structures are built on the host's ray-tracing hardware too (VICTORY_RT_NATIVE=1)");
        }
        on
    })
}

/// Per frame line: bottom-level builds made, their triangles, title builds
/// left out (top level, boxes, a format the host does not take, a buffer
/// without a host copy), host structures made anew, their bytes (MB).
static STATS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
const BUILT: usize = 0;
const TRIANGLES: usize = 1;
const TOP: usize = 2;
const BOXES: usize = 3;
const FORMAT: usize = 4;
const UNMAPPED: usize = 5;
const MADE: usize = 6;
const MADE_BYTES: usize = 7;

/// A triangle geometry as the title gave it.
#[derive(Clone, Copy)]
struct Triangles {
    flags: u32,
    transform: u64,
    index_format: u32,
    vertex_format: u32,
    indices: u32,
    vertices: u32,
    index_buffer: u64,
    vertex_buffer: u64,
    vertex_stride: u64,
}

/// One bottom-level build: the title's destination, its build flags, its
/// triangles.
struct Build {
    dest: u64,
    flags: u32,
    geometries: Vec<Triangles>,
}

/// The host structure of each title destination: the buffer and its size.
static STRUCTURES: Mutex<Option<HashMap<u64, (ID3D12Resource, u64)>>> = Mutex::new(None);

/// The title's batched build of `n` elements at `descs` on its list `list`,
/// after the builder recorded its own: the bottom levels read now, built on
/// the host where the list's calls are translated.
pub(crate) fn batched(list: This, n: u32, descs: u64) {
    if !on() || n == 0 {
        return;
    }
    let Some(bytes) = crate::dxr::title_bytes(descs, ELEMENT_BYTES * (n as usize).min(4096)) else {
        return;
    };
    let mut builds = Vec::new();
    for bytes in bytes.chunks_exact(ELEMENT_BYTES) {
        let Some(element) = Element::parse(bytes).filter(|e| e.desc.plausible()) else {
            continue;
        };
        let inputs = &element.desc.inputs;
        if inputs.top {
            STATS[TOP].fetch_add(1, Relaxed);
            continue;
        }
        let Some(geometries) = crate::dxr::geometries(inputs) else {
            continue;
        };
        let mut triangles = Vec::with_capacity(geometries.len());
        let mut boxes = false;
        for g in geometries {
            match g {
                Geometry::Triangles { flags, transform, index_format, vertex_format, indices, vertices, index_buffer, vertex_buffer, vertex_stride } => {
                    triangles.push(Triangles { flags, transform, index_format, vertex_format, indices, vertices, index_buffer, vertex_buffer, vertex_stride });
                }
                Geometry::Boxes { .. } => boxes = true,
            }
        }
        if boxes || triangles.is_empty() {
            STATS[BOXES].fetch_add(1, Relaxed);
            continue;
        }
        builds.push(Build { dest: element.desc.dest, flags: inputs.flags, geometries: triangles });
    }
    if builds.is_empty() {
        return;
    }
    crate::list::external(
        list,
        Box::new(move |host| {
            for build in &builds {
                record(host, build);
            }
            // Nothing the title bound was changed.
            false
        }),
    );
}

/// The vertex formats the host's DXR takes (tier 1.0).
fn format_ok(format: u32) -> bool {
    matches!(
        DXGI_FORMAT(format as i32),
        DXGI_FORMAT_R32G32_FLOAT
            | DXGI_FORMAT_R32G32B32_FLOAT
            | DXGI_FORMAT_R16G16_FLOAT
            | DXGI_FORMAT_R16G16B16A16_FLOAT
            | DXGI_FORMAT_R16G16_SNORM
            | DXGI_FORMAT_R16G16B16A16_SNORM
    )
}

/// The host address of `len` title bytes at `at`, its host copy brought up
/// to date for `list` (as a draw's buffers are).
fn host_address(list: &crate::host::HostList, at: u64, len: u64) -> Option<u64> {
    let shadow = crate::shadow::find(at, len.max(1))?;
    shadow.refresh(list, at, len.max(1));
    // SAFETY: a live buffer.
    Some(unsafe { shadow.buffer.GetGPUVirtualAddress() } + shadow.offset(at))
}

/// Records the host build of `build` into `list`.
fn record(list: &crate::host::HostList, build: &Build) {
    let Some(host) = crate::host::host() else { return };
    let Ok(device) = host.device.cast::<ID3D12Device5>() else { return };
    let Ok(list4) = list.list.cast::<ID3D12GraphicsCommandList4>() else { return };
    let mut descs = Vec::with_capacity(build.geometries.len());
    let mut triangles = 0u64;
    for g in &build.geometries {
        if !format_ok(g.vertex_format) {
            STATS[FORMAT].fetch_add(1, Relaxed);
            return;
        }
        let vertex_len = u64::from(g.vertices.max(1)) * g.vertex_stride.max(4);
        let index_bytes = match DXGI_FORMAT(g.index_format as i32) {
            DXGI_FORMAT_R16_UINT => 2,
            DXGI_FORMAT_R32_UINT => 4,
            _ => 0,
        };
        let vertices = host_address(list, g.vertex_buffer, vertex_len);
        let indices = if index_bytes > 0 { host_address(list, g.index_buffer, u64::from(g.indices) * index_bytes) } else { Some(0) };
        let transform = if g.transform != 0 { host_address(list, g.transform, 48) } else { Some(0) };
        let (Some(vertices), Some(indices), Some(transform)) = (vertices, indices, transform) else {
            STATS[UNMAPPED].fetch_add(1, Relaxed);
            return;
        };
        triangles += u64::from(if index_bytes > 0 { g.indices } else { g.vertices }) / 3;
        descs.push(D3D12_RAYTRACING_GEOMETRY_DESC {
            Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
            Flags: D3D12_RAYTRACING_GEOMETRY_FLAGS(g.flags as i32),
            Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                    Transform3x4: transform,
                    IndexFormat: DXGI_FORMAT(if index_bytes > 0 { g.index_format as i32 } else { 0 }),
                    VertexFormat: DXGI_FORMAT(g.vertex_format as i32),
                    IndexCount: if index_bytes > 0 { g.indices } else { 0 },
                    VertexCount: g.vertices,
                    IndexBuffer: indices,
                    VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE { StartAddress: vertices, StrideInBytes: g.vertex_stride },
                },
            },
        });
    }
    // The standard build flags (allow update and compaction, fast trace or
    // build, minimal memory); each host build is whole.
    let flags = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS((build.flags & 0x1F) as i32);
    let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
        Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
        Flags: flags,
        NumDescs: descs.len() as u32,
        DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
        Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 { pGeometryDescs: descs.as_ptr() },
    };
    let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
    // SAFETY: the inputs point at `descs`, alive for the call.
    unsafe { device.GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut info) };
    if info.ResultDataMaxSizeInBytes == 0 {
        return;
    }
    let Some(dest) = structure(&host.device, build.dest, info.ResultDataMaxSizeInBytes) else { return };
    let Some(scratch) = buffer(&host.device, info.ScratchDataSizeInBytes.max(256), D3D12_RESOURCE_STATE_UNORDERED_ACCESS) else {
        return;
    };
    list.keep(&scratch);
    list.keep(&dest);
    // SAFETY: an open list; live buffers; the inputs point at `descs`.
    unsafe {
        let desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
            DestAccelerationStructureData: dest.GetGPUVirtualAddress(),
            Inputs: inputs,
            SourceAccelerationStructureData: 0,
            ScratchAccelerationStructureData: scratch.GetGPUVirtualAddress(),
        };
        list4.BuildRaytracingAccelerationStructure(&desc, None);
        list.list.ResourceBarrier(&[D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER { pResource: std::mem::ManuallyDrop::new(Some(dest.clone())) }),
            },
        }]);
    }
    STATS[BUILT].fetch_add(1, Relaxed);
    STATS[TRIANGLES].fetch_add(triangles, Relaxed);
}

/// The host structure of title destination `dest`, of at least `size` bytes.
fn structure(device: &ID3D12Device, dest: u64, size: u64) -> Option<ID3D12Resource> {
    let mut all = STRUCTURES.lock().unwrap_or_else(|e| e.into_inner());
    let all = all.get_or_insert_with(HashMap::new);
    if let Some((resource, held)) = all.get(&dest)
        && *held >= size
    {
        return Some(resource.clone());
    }
    let resource = buffer(device, size, D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE)?;
    STATS[MADE].fetch_add(1, Relaxed);
    STATS[MADE_BYTES].fetch_add(size, Relaxed);
    all.insert(dest, (resource.clone(), size));
    Some(resource)
}

/// A buffer of `size` bytes on the card, for unordered access, in `state`.
fn buffer(device: &ID3D12Device, size: u64, state: D3D12_RESOURCE_STATES) -> Option<ID3D12Resource> {
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.next_multiple_of(256),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    let mut resource: Option<ID3D12Resource> = None;
    // SAFETY: plain object creation.
    unsafe { device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut resource) }.ok()?;
    resource
}

/// For the frame line.
pub(crate) fn line(frames: f64) {
    if !on() || frames <= 0.0 {
        return;
    }
    let s: Vec<f64> = STATS.iter().map(|n| n.swap(0, Relaxed) as f64).collect();
    tracing::info!(
        "native ray tracing per frame (VICTORY_RT_NATIVE): {:.1} bottom levels built on the host's RT hardware, {:.0} triangles; \
         left out: {:.1} top levels, {:.1} with boxes, {:.1} vertex formats the host does not take, {:.1} buffers without a host \
         copy; host structures made {:.0} ({:.0} MB) since the last line",
        s[BUILT] / frames,
        s[TRIANGLES] / frames,
        s[TOP] / frames,
        s[BOXES] / frames,
        s[FORMAT] / frames,
        s[UNMAPPED] / frames,
        s[MADE],
        s[MADE_BYTES] / 1048576.0,
    );
}

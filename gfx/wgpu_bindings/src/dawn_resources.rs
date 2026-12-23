/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Resource creation for the Dawn-backed server.

use std::ffi::c_void;
use std::sync::Arc;

use wgpu_core_remote_types::binding_model::{
    BindGroupDescriptor, BindGroupLayoutDescriptor, BindingResource,
};
use wgpu_core_remote_types::pipelines::{
    ComputePipelineDescriptor, ProgrammableStageDescriptor, RenderPipelineDescriptor,
};
use wgpu_core_remote_types::{
    id, BufferDescriptor, PipelineLayoutDescriptor, QuerySetDescriptor, SamplerDescriptor,
    TextureDescriptor, TextureViewDescriptor,
};

use crate::dawn_server::*;
use crate::dawn_sys::*;

fn extent(e: &wgt::Extent3d) -> WGPUExtent3D {
    WGPUExtent3D {
        width: e.width,
        height: e.height,
        depthOrArrayLayers: e.depth_or_array_layers,
    }
}

fn origin(o: &wgt::Origin3d) -> WGPUOrigin3D {
    WGPUOrigin3D {
        x: o.x,
        y: o.y,
        z: o.z,
    }
}

struct Constants {
    entries: Vec<WGPUConstantEntry>,
    // Keeps the key strings alive for the lifetime of `entries`.
    _keys: Vec<String>,
}

fn constants(stage: &ProgrammableStageDescriptor<'_>) -> Constants {
    let keys: Vec<String> = stage.constants.keys().cloned().collect();
    let entries = keys
        .iter()
        .map(|k| WGPUConstantEntry {
            nextInChain: std::ptr::null_mut(),
            key: sv(k),
            value: stage.constants[k],
        })
        .collect();
    Constants {
        entries,
        _keys: keys,
    }
}

impl DawnServer {
    fn dev(&self, id: id::DeviceId) -> Option<H> {
        self.device(id)
    }

    // ---- Buffers --------------------------------------------------------

    pub fn create_buffer(
        &self,
        device_id: id::DeviceId,
        buffer_id: id::BufferId,
        desc: &BufferDescriptor<'_>,
        error: bool,
    ) {
        let Some(device) = self.dev(device_id) else { return };
        let mut d: WGPUBufferDescriptor = zeroed();
        d.label = opt_sv(&desc.label);
        d.usage = desc.usage.bits() as u64;
        d.size = desc.size;
        d.mappedAtCreation = desc.mapped_at_creation as u32;
        let handle = unsafe {
            if error {
                dawn!(self, deviceCreateErrorBuffer(device.ptr(), &d))
            } else {
                dawn!(self, deviceCreateBuffer(device.ptr(), &d))
            }
        };
        if let Some(h) = H::from_ptr(handle) {
            self.objs.lock().unwrap().buffers.insert(buffer_id.into_raw(), h);
        }
    }

    pub fn buffer_remove(&self, id: id::BufferId) {
        let h = self.objs.lock().unwrap().buffers.remove(&id.into_raw());
        if let Some(h) = h {
            unsafe {
                dawn!(self, bufferRelease(h.ptr()));
            }
        }
    }

    pub fn buffer_destroy(&self, id: id::BufferId) {
        if let Some(h) = lookup!(self, buffers, id) {
            unsafe {
                dawn!(self, bufferDestroy(h.ptr()));
            }
        }
    }

    pub fn buffer_unmap(&self, id: id::BufferId) {
        if let Some(h) = lookup!(self, buffers, id) {
            unsafe {
                dawn!(self, bufferUnmap(h.ptr()));
            }
        }
    }

    /// Returns a pointer to and the length of the currently mapped range.
    pub fn buffer_mapped_range(
        &self,
        id: id::BufferId,
        offset: u64,
        size: Option<u64>,
    ) -> Option<(*mut u8, u64)> {
        let h = lookup!(self, buffers, id)?;
        let size = size.map(|s| s as usize).unwrap_or(usize::MAX);
        unsafe {
            let mut ptr = dawn!(self, bufferGetMappedRange(h.ptr(), offset as usize, size));
            if ptr.is_null() {
                ptr = dawn!(self, bufferGetConstMappedRange(h.ptr(), offset as usize, size)) as *mut c_void;
            }
            if ptr.is_null() {
                return None;
            }
            let len = if size == usize::MAX {
                dawn!(self, bufferGetSize(h.ptr())).saturating_sub(offset)
            } else {
                size as u64
            };
            Some((ptr as *mut u8, len))
        }
    }

    /// Starts a map operation; `done` is invoked from an event flush.
    pub fn buffer_map_async(
        &self,
        id: id::BufferId,
        mode: wgt::MapMode,
        offset: u64,
        size: u64,
        closure: crate::server::BufferMapClosure,
        wait: bool,
    ) -> Option<WGPUMapAsyncStatus> {
        struct Ctx {
            events: Arc<Events>,
            closure: Option<crate::server::BufferMapClosure>,
            blocking_status: Option<*mut u32>,
        }
        unsafe extern "C" fn cb(
            status: WGPUMapAsyncStatus,
            _message: WGPUStringView,
            userdata1: *mut c_void,
            _u2: *mut c_void,
        ) {
            let mut ctx = Box::from_raw(userdata1 as *mut Ctx);
            if let Some(out) = ctx.blocking_status {
                // The blocking caller consumes the status directly.
                *out = status;
                return;
            }
            if let Some(closure) = ctx.closure.take() {
                ctx.events.push(Event::BufferMap(closure, status));
            }
        }
        let Some(h) = lookup!(self, buffers, id) else {
            self.events
                .push(Event::BufferMap(closure, WGPUMapAsyncStatus_Aborted));
            return None;
        };
        let mut blocking_status: u32 = WGPUMapAsyncStatus_Error;
        let ctx = Box::into_raw(Box::new(Ctx {
            events: self.events.clone(),
            closure: Some(closure),
            blocking_status: if wait {
                Some(&mut blocking_status as *mut u32)
            } else {
                None
            },
        }));
        let dawn_mode = match mode {
            wgt::MapMode::Read => 1u64,
            wgt::MapMode::Write => 2u64,
        };
        if !wait {
            self.events.expect();
        }
        unsafe {
            let info = WGPUBufferMapCallbackInfo {
                nextInChain: std::ptr::null_mut(),
                mode: if wait {
                    WGPUCallbackMode_WaitAnyOnly
                } else {
                    WGPUCallbackMode_AllowSpontaneous
                },
                callback: Some(cb),
                userdata1: ctx as *mut c_void,
                userdata2: std::ptr::null_mut(),
            };
            let future = dawn!(
                self,
                bufferMapAsync(h.ptr(), dawn_mode, offset as usize, size as usize, info)
            );
            if wait {
                self.wait_future(future);
                return Some(blocking_status);
            }
        }
        None
    }

    // ---- Textures -------------------------------------------------------

    pub fn create_texture(
        &self,
        device_id: id::DeviceId,
        texture_id: id::TextureId,
        desc: &TextureDescriptor<'_>,
        error: bool,
    ) {
        let Some(device) = self.dev(device_id) else { return };
        let view_formats: Vec<u32> = desc.view_formats.iter().map(|f| texture_format(*f)).collect();
        let mut d: WGPUTextureDescriptor = zeroed();
        d.label = opt_sv(&desc.label);
        d.usage = desc.usage.bits() as u64;
        d.dimension = texture_dimension(desc.dimension);
        d.size = extent(&desc.size);
        d.format = texture_format(desc.format);
        d.mipLevelCount = desc.mip_level_count;
        d.sampleCount = desc.sample_count;
        d.viewFormatCount = view_formats.len();
        d.viewFormats = view_formats.as_ptr();
        let handle = unsafe {
            if error {
                dawn!(self, deviceCreateErrorTexture(device.ptr(), &d))
            } else {
                dawn!(self, deviceCreateTexture(device.ptr(), &d))
            }
        };
        if let Some(h) = H::from_ptr(handle) {
            self.objs.lock().unwrap().textures.insert(texture_id.into_raw(), h);
        }
    }

    /// Imports a texture from a DXGI shared handle (e.g. a decoded video
    /// frame). Access is begun immediately; [`Self::wait_shared_fence`] re-begins
    /// it with the producer's fence.
    pub fn import_shared_texture(
        &self,
        device_id: id::DeviceId,
        id: id::TextureId,
        desc: &TextureDescriptor<'_>,
        handle: *mut c_void,
    ) -> bool {
        let Some(device) = self.dev(device_id) else { return false };
        let mut handle_desc: WGPUSharedTextureMemoryDXGISharedHandleDescriptor = zeroed();
        handle_desc.chain.sType = WGPUSType_SharedTextureMemoryDXGISharedHandleDescriptor;
        handle_desc.handle = handle;
        let mut md: WGPUSharedTextureMemoryDescriptor = zeroed();
        md.nextInChain = &mut handle_desc.chain;
        let memory = unsafe { dawn!(self, deviceImportSharedTextureMemory(device.ptr(), &md)) };
        let Some(memory) = H::from_ptr(memory) else {
            self.create_texture(device_id, id, desc, true);
            return false;
        };
        let mut d: WGPUTextureDescriptor = zeroed();
        d.label = opt_sv(&desc.label);
        d.usage = desc.usage.bits() as u64;
        d.dimension = texture_dimension(desc.dimension);
        d.size = extent(&desc.size);
        d.format = texture_format(desc.format);
        d.mipLevelCount = desc.mip_level_count;
        d.sampleCount = desc.sample_count;
        let texture =
            unsafe { dawn!(self, sharedTextureMemoryCreateTexture(memory.ptr(), &d)) };
        let Some(texture) = H::from_ptr(texture) else {
            unsafe { dawn!(self, sharedTextureMemoryRelease(memory.ptr())) };
            self.create_texture(device_id, id, desc, true);
            return false;
        };
        let mut begin: WGPUSharedTextureMemoryBeginAccessDescriptor = zeroed();
        begin.concurrentRead = 1;
        begin.initialized = 1;
        let status = unsafe {
            dawn!(
                self,
                sharedTextureMemoryBeginAccess(memory.ptr(), texture.ptr(), &begin)
            )
        };
        let mut objs = self.objs.lock().unwrap();
        objs.textures.insert(id.into_raw(), texture);
        objs.shared_memories.insert(id.into_raw(), memory);
        status == WGPUStatus_Success
    }

    /// Creates a canvas texture backed by a texture shared with the compositor.
    /// On failure no texture is created and no error is reported, so that the
    /// caller can fall back to a regular texture presented by readback.
    #[cfg(target_os = "windows")]
    pub fn create_swap_chain_texture(
        &self,
        parent: crate::server::WebGPUParentPtr,
        swap_chain_id: crate::SwapChainId,
        device_id: id::DeviceId,
        texture_id: id::TextureId,
        desc: &TextureDescriptor<'_>,
    ) -> bool {
        // The shared texture isn't typeless, so it can't be reinterpreted.
        if desc.view_formats.iter().any(|f| *f != desc.format) {
            return false;
        }
        let Some(device) = self.dev(device_id) else { return false };
        let Some(handle) = crate::server::create_shared_texture_for_swap_chain(
            parent,
            swap_chain_id,
            device_id,
            texture_id,
            desc,
        ) else {
            return false;
        };

        let mut handle_desc: WGPUSharedTextureMemoryDXGISharedHandleDescriptor = zeroed();
        handle_desc.chain.sType = WGPUSType_SharedTextureMemoryDXGISharedHandleDescriptor;
        handle_desc.handle = handle;
        let mut md: WGPUSharedTextureMemoryDescriptor = zeroed();
        md.nextInChain = &mut handle_desc.chain;
        let mut d: WGPUTextureDescriptor = zeroed();
        d.label = opt_sv(&desc.label);
        d.usage = desc.usage.bits() as u64;
        d.dimension = texture_dimension(desc.dimension);
        d.size = extent(&desc.size);
        d.format = texture_format(desc.format);
        d.mipLevelCount = desc.mip_level_count;
        d.sampleCount = desc.sample_count;
        // A recycled texture holds an old frame, so leave `initialized` unset to
        // have it cleared unless it is fully overwritten.
        let begin: WGPUSharedTextureMemoryBeginAccessDescriptor = zeroed();

        let filters = [
            WGPUErrorFilter_Validation,
            WGPUErrorFilter_OutOfMemory,
            WGPUErrorFilter_Internal,
        ];
        for filter in filters {
            self.push_error_scope(device, filter);
        }
        let (memory, texture, status) = unsafe {
            let memory = dawn!(self, deviceImportSharedTextureMemory(device.ptr(), &md));
            let texture = dawn!(self, sharedTextureMemoryCreateTexture(memory, &d));
            let status = dawn!(self, sharedTextureMemoryBeginAccess(memory, texture, &begin));
            (memory, texture, status)
        };
        let mut ok = status == WGPUStatus_Success;
        for _ in filters {
            if let Some((_, message)) = self.pop_error_scope_blocking(device) {
                log::error!("Dawn: sharing a canvas texture failed: {message}");
                ok = false;
            }
        }
        let (Some(memory), Some(texture), true) = (H::from_ptr(memory), H::from_ptr(texture), ok)
        else {
            unsafe {
                if !texture.is_null() {
                    dawn!(self, textureRelease(texture));
                }
                if !memory.is_null() {
                    dawn!(self, sharedTextureMemoryRelease(memory));
                }
            }
            return false;
        };
        let mut objs = self.objs.lock().unwrap();
        objs.textures.insert(texture_id.into_raw(), texture);
        objs.shared_memories.insert(texture_id.into_raw(), memory);
        true
    }

    /// Makes the given imported textures wait on the given shared fence value
    /// before their next use on the GPU.
    pub fn wait_shared_fence(
        &self,
        queue_id: id::QueueId,
        fence_handle: *mut c_void,
        value: u64,
        texture_ids: &[id::TextureId],
    ) -> bool {
        let (device, pairs) = {
            let objs = self.objs.lock().unwrap();
            let Some(queue) = objs.queues.get(&queue_id.into_raw()).copied() else {
                return false;
            };
            let Some(device) = objs.devices.values().find(|d| d.queue == queue).map(|d| d.handle)
            else {
                return false;
            };
            let pairs: Vec<(H, H)> = texture_ids
                .iter()
                .filter_map(|id| {
                    let id = id.into_raw();
                    Some((*objs.shared_memories.get(&id)?, *objs.textures.get(&id)?))
                })
                .collect();
            (device, pairs)
        };
        let mut fence_desc: WGPUSharedFenceDXGISharedHandleDescriptor = zeroed();
        fence_desc.chain.sType = WGPUSType_SharedFenceDXGISharedHandleDescriptor;
        fence_desc.handle = fence_handle;
        let mut fd: WGPUSharedFenceDescriptor = zeroed();
        fd.nextInChain = &mut fence_desc.chain;
        let fence = unsafe { dawn!(self, deviceImportSharedFence(device.ptr(), &fd)) };
        if fence.is_null() {
            return false;
        }
        let mut ok = true;
        for (memory, texture) in pairs {
            unsafe {
                let mut end: WGPUSharedTextureMemoryEndAccessState = zeroed();
                dawn!(self, sharedTextureMemoryEndAccess(memory.ptr(), texture.ptr(), &mut end));
                dawn!(self, sharedTextureMemoryEndAccessStateFreeMembers(end));
                let fences = [fence];
                let values = [value];
                let mut begin: WGPUSharedTextureMemoryBeginAccessDescriptor = zeroed();
                begin.concurrentRead = 1;
                begin.initialized = 1;
                begin.fenceCount = 1;
                begin.fences = fences.as_ptr();
                begin.signaledValueCount = 1;
                begin.signaledValues = values.as_ptr();
                ok &= dawn!(
                    self,
                    sharedTextureMemoryBeginAccess(memory.ptr(), texture.ptr(), &begin)
                ) == WGPUStatus_Success;
            }
        }
        unsafe { dawn!(self, sharedFenceRelease(fence)) };
        ok
    }

    fn shared_texture_release(&self, id: id::TextureId) {
        let (memory, texture) = {
            let mut objs = self.objs.lock().unwrap();
            let m = objs.shared_memories.remove(&id.into_raw());
            (m, objs.textures.get(&id.into_raw()).copied())
        };
        if let (Some(m), Some(t)) = (memory, texture) {
            unsafe {
                let mut end: WGPUSharedTextureMemoryEndAccessState = zeroed();
                dawn!(self, sharedTextureMemoryEndAccess(m.ptr(), t.ptr(), &mut end));
                dawn!(self, sharedTextureMemoryEndAccessStateFreeMembers(end));
                dawn!(self, sharedTextureMemoryRelease(m.ptr()));
            }
        }
    }

    pub fn texture_remove(&self, id: id::TextureId) {
        self.shared_texture_release(id);
        let h =self.objs.lock().unwrap().textures.remove(&id.into_raw());
        if let Some(h) = h {
            unsafe {
                dawn!(self, textureRelease(h.ptr()));
            }
        }
    }

    pub fn texture_destroy(&self, id: id::TextureId) {
        self.shared_texture_release(id);
        if let Some(h) = lookup!(self, textures, id) {
            unsafe {
                dawn!(self, textureDestroy(h.ptr()));
            }
        }
    }

    pub fn texture_create_view(
        &self,
        texture_id: id::TextureId,
        view_id: id::TextureViewId,
        desc: &TextureViewDescriptor<'_>,
    ) {
        let Some(texture) = lookup!(self, textures, texture_id) else { return };
        let mut d: WGPUTextureViewDescriptor = zeroed();
        d.label = opt_sv(&desc.label);
        d.format = desc.format.map(texture_format).unwrap_or(0);
        d.dimension = desc.dimension.map(texture_view_dimension).unwrap_or(0);
        d.baseMipLevel = desc.range.base_mip_level;
        d.mipLevelCount = desc.range.mip_level_count.unwrap_or(UNDEFINED_U32);
        d.baseArrayLayer = desc.range.base_array_layer;
        d.arrayLayerCount = desc.range.array_layer_count.unwrap_or(UNDEFINED_U32);
        d.aspect = texture_aspect(desc.range.aspect);
        d.usage = desc.usage.map(|u| u.bits() as u64).unwrap_or(0);
        let handle = unsafe { dawn!(self, textureCreateView(texture.ptr(), &d)) };
        if let Some(h) = H::from_ptr(handle) {
            self.objs
                .lock()
                .unwrap()
                .texture_views
                .insert(view_id.into_raw(), h);
        }
    }

    pub fn texture_view_remove(&self, id: id::TextureViewId) {
        let h = self.objs.lock().unwrap().texture_views.remove(&id.into_raw());
        if let Some(h) = h {
            unsafe {
                dawn!(self, textureViewRelease(h.ptr()));
            }
        }
    }

    // ---- Samplers and binding -------------------------------------------

    pub fn create_sampler(
        &self,
        device_id: id::DeviceId,
        id: id::SamplerId,
        desc: &SamplerDescriptor<'_>,
    ) {
        let Some(device) = self.dev(device_id) else { return };
        let mut d: WGPUSamplerDescriptor = zeroed();
        d.label = opt_sv(&desc.label);
        d.addressModeU = address_mode(desc.address_modes[0]);
        d.addressModeV = address_mode(desc.address_modes[1]);
        d.addressModeW = address_mode(desc.address_modes[2]);
        d.magFilter = filter_mode(desc.mag_filter);
        d.minFilter = filter_mode(desc.min_filter);
        d.mipmapFilter = mipmap_filter_mode(desc.mipmap_filter);
        d.lodMinClamp = desc.lod_min_clamp;
        d.lodMaxClamp = desc.lod_max_clamp;
        d.compare = desc.compare.map(compare_function).unwrap_or(0);
        d.maxAnisotropy = desc.anisotropy_clamp;
        let handle = unsafe { dawn!(self, deviceCreateSampler(device.ptr(), &d)) };
        if let Some(h) = H::from_ptr(handle) {
            self.objs.lock().unwrap().samplers.insert(id.into_raw(), h);
        }
    }

    pub fn create_bind_group_layout(
        &self,
        device_id: id::DeviceId,
        id: id::BindGroupLayoutId,
        desc: &BindGroupLayoutDescriptor<'_>,
    ) {
        let Some(device) = self.dev(device_id) else { return };
        let ext_layouts: Vec<Box<WGPUExternalTextureBindingLayout>> = desc
            .entries
            .iter()
            .filter(|e| e.external_texture)
            .map(|_| {
                let mut l: Box<WGPUExternalTextureBindingLayout> = Box::new(zeroed());
                l.chain.sType = WGPUSType_ExternalTextureBindingLayout;
                l
            })
            .collect();
        let mut ext_iter = ext_layouts.iter();
        let entries: Vec<WGPUBindGroupLayoutEntry> = desc
            .entries
            .iter()
            .map(|e| {
                let mut out: WGPUBindGroupLayoutEntry = zeroed();
                out.binding = e.binding;
                out.visibility = e.visibility.bits() as u64;
                if let Some(b) = e.buffer.as_ref() {
                    out.buffer.type_ = buffer_binding_type(b.ty);
                    out.buffer.hasDynamicOffset = b.has_dynamic_offset as u32;
                    out.buffer.minBindingSize = b.min_binding_size.map(|s| s.get()).unwrap_or(0);
                }
                if let Some(s) = e.sampler.as_ref() {
                    out.sampler.type_ = sampler_binding_type(s.ty);
                }
                if let Some(t) = e.texture.as_ref() {
                    out.texture.sampleType = texture_sample_type(t.sample_type);
                    out.texture.viewDimension = texture_view_dimension(t.view_dimension);
                    out.texture.multisampled = t.multisampled as u32;
                }
                if let Some(s) = e.storage_texture.as_ref() {
                    out.storageTexture.access = storage_texture_access(s.access);
                    out.storageTexture.format = texture_format(s.format);
                    out.storageTexture.viewDimension = texture_view_dimension(s.view_dimension);
                }
                if e.external_texture {
                    if let Some(l) = ext_iter.next() {
                        out.nextInChain = &**l as *const _ as *mut WGPUChainedStruct;
                    }
                }
                out
            })
            .collect();
        let mut d: WGPUBindGroupLayoutDescriptor = zeroed();
        d.label = opt_sv(&desc.label);
        d.entryCount = entries.len();
        d.entries = entries.as_ptr();
        let handle = unsafe { dawn!(self, deviceCreateBindGroupLayout(device.ptr(), &d)) };
        if let Some(h) = H::from_ptr(handle) {
            self.objs
                .lock()
                .unwrap()
                .bind_group_layouts
                .insert(id.into_raw(), h);
        }
    }

    pub fn create_pipeline_layout(
        &self,
        device_id: id::DeviceId,
        id: id::PipelineLayoutId,
        desc: &PipelineLayoutDescriptor<'_>,
    ) {
        let Some(device) = self.dev(device_id) else { return };
        let layouts: Vec<WGPUBindGroupLayout> = {
            let objs = self.objs.lock().unwrap();
            desc.bind_group_layouts
                .iter()
                .map(|l| {
                    l.and_then(|l| objs.bind_group_layouts.get(&l.into_raw()).copied())
                        .map(|h| h.ptr())
                        .unwrap_or(std::ptr::null_mut())
                })
                .collect()
        };
        let mut d: WGPUPipelineLayoutDescriptor = zeroed();
        d.label = opt_sv(&desc.label);
        d.bindGroupLayoutCount = layouts.len();
        d.bindGroupLayouts = layouts.as_ptr();
        d.immediateSize = desc.immediate_size;
        let handle = unsafe { dawn!(self, deviceCreatePipelineLayout(device.ptr(), &d)) };
        if let Some(h) = H::from_ptr(handle) {
            self.objs
                .lock()
                .unwrap()
                .pipeline_layouts
                .insert(id.into_raw(), h);
        }
    }

    pub fn create_bind_group(
        &self,
        device_id: id::DeviceId,
        id: id::BindGroupId,
        desc: &BindGroupDescriptor<'_>,
    ) {
        let Some(device) = self.dev(device_id) else { return };
        let objs = self.objs.lock().unwrap();
        let Some(layout) = objs.bind_group_layouts.get(&desc.layout.into_raw()).copied() else {
            return;
        };
        // Keeps the boxed chained structs alive until the descriptor is consumed.
        let chains: std::sync::Mutex<Vec<Box<WGPUExternalTextureBindingEntry>>> =
            std::sync::Mutex::new(Vec::new());
        let entries: Vec<WGPUBindGroupEntry> = desc
            .entries
            .iter()
            .map(|e| {
                let mut out: WGPUBindGroupEntry = zeroed();
                out.binding = e.binding;
                match &e.resource {
                    BindingResource::Buffer(b) => {
                        out.buffer = objs
                            .buffers
                            .get(&b.buffer.into_raw())
                            .map(|h| h.ptr())
                            .unwrap_or(std::ptr::null_mut());
                        out.offset = b.offset;
                        out.size = b.size.to_std().unwrap_or(WHOLE_SIZE);
                    }
                    BindingResource::Sampler(s) => {
                        out.sampler = objs
                            .samplers
                            .get(&s.into_raw())
                            .map(|h| h.ptr())
                            .unwrap_or(std::ptr::null_mut());
                    }
                    BindingResource::TextureView(v) => {
                        out.textureView = objs
                            .texture_views
                            .get(&v.into_raw())
                            .map(|h| h.ptr())
                            .unwrap_or(std::ptr::null_mut());
                    }
                    BindingResource::ExternalTexture(t) => {
                        let mut chain: Box<WGPUExternalTextureBindingEntry> = Box::new(zeroed());
                        chain.chain.sType = WGPUSType_ExternalTextureBindingEntry;
                        chain.externalTexture = objs
                            .external_textures
                            .get(&t.into_raw())
                            .map(|h| h.ptr())
                            .unwrap_or(std::ptr::null_mut());
                        out.nextInChain = &mut chain.chain;
                        chains.lock().unwrap().push(chain);
                    }
                }
                out
            })
            .collect();
        drop(objs);
        let mut d: WGPUBindGroupDescriptor = zeroed();
        d.label = opt_sv(&desc.label);
        d.layout = layout.ptr();
        d.entryCount = entries.len();
        d.entries = entries.as_ptr();
        let handle = unsafe { dawn!(self, deviceCreateBindGroup(device.ptr(), &d)) };
        if let Some(h) = H::from_ptr(handle) {
            self.objs.lock().unwrap().bind_groups.insert(id.into_raw(), h);
        }
    }

    // ---- External textures ----------------------------------------------

    pub fn external_texture_remove(&self, id: id::ExternalTextureId) {
        let h = self.objs.lock().unwrap().external_textures.remove(&id.into_raw());
        if let Some(h) = h {
            unsafe {
                dawn!(self, externalTextureRelease(h.ptr()));
            }
        }
    }

    pub fn external_texture_destroy(&self, id: id::ExternalTextureId) {
        if let Some(h) = lookup!(self, external_textures, id) {
            unsafe {
                dawn!(self, externalTextureDestroy(h.ptr()));
            }
        }
    }

    pub fn create_external_texture(
        &self,
        owner: crate::server::WebGPUParentPtr,
        device_id: id::DeviceId,
        id: id::ExternalTextureId,
        desc: &crate::ExternalTextureDescriptor<Option<std::borrow::Cow<'_, str>>>,
    ) {
        let Some(device) = self.dev(device_id) else { return };
        let source = desc.source.and_then(|s| {
            let d = crate::server::external_texture_source_descriptor(owner, s, desc.color_space);
            let planes: Vec<id::TextureViewId> = unsafe { d.planes.as_slice() }.to_vec();
            if planes.is_empty() {
                None
            } else {
                Some((d, planes))
            }
        });
        let mut d: WGPUExternalTextureDescriptor = zeroed();
        d.label = opt_sv(&desc.label);
        let Some((src, planes)) = source else {
            let handle = unsafe { dawn!(self, deviceCreateErrorExternalTexture(device.ptr())) };
            if let Some(h) = H::from_ptr(handle) {
                self.objs.lock().unwrap().external_textures.insert(id.into_raw(), h);
            }
            return;
        };
        let plane = |i: usize| {
            planes
                .get(i)
                .and_then(|p| lookup!(self, texture_views, *p))
                .map(|h| h.ptr())
                .unwrap_or(std::ptr::null_mut())
        };
        // Dawn supports at most two planes; Yu12 sources are rejected.
        if planes.len() > 2 {
            let handle = unsafe { dawn!(self, deviceCreateErrorExternalTexture(device.ptr())) };
            if let Some(h) = H::from_ptr(handle) {
                self.objs.lock().unwrap().external_textures.insert(id.into_raw(), h);
            }
            self.inject_error(
                device,
                crate::FfiErrorFilter::Internal,
                "Three-plane external textures are not supported",
            );
            return;
        }
        d.plane0 = plane(0);
        d.plane1 = plane(1);

        let st = &src.sample_transform;
        let (w, h) = (src.width, src.height);
        d.cropOrigin = WGPUOrigin2D {
            x: (st[4].max(0.0) * w as f32).round() as u32,
            y: (st[5].max(0.0) * h as f32).round() as u32,
        };
        d.cropSize = WGPUExtent2D {
            width: (st[0].abs() * w as f32).round().max(1.0) as u32,
            height: (st[3].abs() * h as f32).round().max(1.0) as u32,
        };
        d.apparentSize = WGPUExtent2D { width: w, height: h };
        d.mirrored = (st[0] < 0.0) as u32;
        d.rotation = WGPUExternalTextureRotation_Rotate0Degrees;

        let rgba = matches!(src.format, wgt::ExternalTextureFormat::Rgba);
        d.doYuvToRgbConversionOnly = 0;
        // 4x4 column-major to 3x4 row-major.
        let mut yuv = [0f32; 12];
        for r in 0..3 {
            for c in 0..4 {
                yuv[r * 4 + c] = src.yuv_conversion_matrix[c * 4 + r];
            }
        }
        let mut gamut = [0f32; 9];
        for r in 0..3 {
            for c in 0..3 {
                gamut[r * 3 + c] = src.gamut_conversion_matrix[c * 3 + r];
            }
        }
        // Dawn parameters are {G, A, B, C, D, E, F} for
        //   y = (A x + B)^G + E  for x >= D,  y = C x + F  otherwise.
        // The source function is the inverse of the wgpu one (decode); the
        // destination function is the wgpu one, a * x^(1/g) - (a - 1), written
        // as (a^g x)^(1/g) + (1 - a).
        let decode = |f: &wgt::ExternalTextureTransferFunction| {
            [f.g, 1.0 / f.a, (f.a - 1.0) / f.a, 1.0 / f.k, f.k * f.b, 0.0, 0.0]
        };
        let encode = |f: &wgt::ExternalTextureTransferFunction| {
            [1.0 / f.g, f.a.powf(f.g), 0.0, f.k, f.b, 1.0 - f.a, 0.0]
        };
        let src_tf = decode(&src.src_transfer_function);
        let dst_tf = encode(&src.dst_transfer_function);
        if !rgba {
            d.yuvToRgbConversionMatrix = yuv.as_ptr();
        }
        d.srcTransferFunctionParameters = src_tf.as_ptr();
        d.dstTransferFunctionParameters = dst_tf.as_ptr();
        d.gamutConversionMatrix = gamut.as_ptr();

        let handle = unsafe { dawn!(self, deviceCreateExternalTexture(device.ptr(), &d)) };
        if let Some(h) = H::from_ptr(handle) {
            self.objs.lock().unwrap().external_textures.insert(id.into_raw(), h);
        }
    }

    // ---- Shaders and pipelines ------------------------------------------

    pub fn create_shader_module(
        &self,
        device_id: id::DeviceId,
        id: id::ShaderModuleId,
        label: &Option<std::borrow::Cow<'_, str>>,
        code: &str,
    ) -> Vec<crate::ShaderModuleCompilationMessage> {
        let Some(device) = self.dev(device_id) else {
            return Vec::new();
        };
        let mut wgsl: WGPUShaderSourceWGSL = zeroed();
        wgsl.chain.sType = WGPUSType_ShaderSourceWGSL;
        wgsl.code = sv(code);
        let mut d: WGPUShaderModuleDescriptor = zeroed();
        d.nextInChain = &mut wgsl.chain;
        d.label = opt_sv(label);
        let handle = unsafe { dawn!(self, deviceCreateShaderModule(device.ptr(), &d)) };
        let Some(h) = H::from_ptr(handle) else {
            return Vec::new();
        };
        self.objs
            .lock()
            .unwrap()
            .shader_modules
            .insert(id.into_raw(), h);
        self.compilation_messages(h, code)
    }

    fn compilation_messages(
        &self,
        module: H,
        code: &str,
    ) -> Vec<crate::ShaderModuleCompilationMessage> {
        struct Out(Vec<crate::ShaderModuleCompilationMessage>, String);
        unsafe extern "C" fn cb(
            _status: WGPUCompilationInfoRequestStatus,
            info: *const WGPUCompilationInfo,
            userdata1: *mut c_void,
            _u2: *mut c_void,
        ) {
            let out = &mut *(userdata1 as *mut Out);
            if info.is_null() {
                return;
            }
            let info = &*info;
            if info.messages.is_null() {
                return;
            }
            for m in std::slice::from_raw_parts(info.messages, info.messageCount) {
                let message_type = if m.type_ == WGPUCompilationMessageType_Error {
                    wgt::CompilationMessageType::Error
                } else if m.type_ == WGPUCompilationMessageType_Warning {
                    wgt::CompilationMessageType::Warning
                } else {
                    wgt::CompilationMessageType::Info
                };
                let text = sv_to_string(&m.message);
                // Dawn reports UTF-8 byte offsets; WebGPU wants UTF-16 code units.
                let utf16 = |byte: u64, src: &str| -> u64 {
                    let byte = (byte as usize).min(src.len());
                    let byte = (0..=byte).rev().find(|&i| src.is_char_boundary(i)).unwrap_or(0);
                    src[..byte].encode_utf16().count() as u64
                };
                let start = utf16(m.offset, &out.1);
                let end = utf16(m.offset + m.length, &out.1);
                out.0.push(crate::ShaderModuleCompilationMessage {
                    line_number: m.lineNum,
                    line_pos: m.linePos,
                    utf16_offset: start,
                    utf16_length: end.saturating_sub(start),
                    message: text,
                    message_type,
                });
            }
        }
        let mut out = Out(Vec::new(), code.to_string());
        unsafe {
            let info = WGPUCompilationInfoCallbackInfo {
                nextInChain: std::ptr::null_mut(),
                mode: WGPUCallbackMode_WaitAnyOnly,
                callback: Some(cb),
                userdata1: &mut out as *mut Out as *mut c_void,
                userdata2: std::ptr::null_mut(),
            };
            let future = dawn!(self, shaderModuleGetCompilationInfo(module.ptr(), info));
            self.wait_future(future);
        }
        out.0
    }

    pub fn create_compute_pipeline(
        &self,
        device_id: id::DeviceId,
        id: id::ComputePipelineId,
        desc: &ComputePipelineDescriptor<'_>,
        is_async: bool,
    ) {
        let Some(device) = self.dev(device_id) else { return };
        let (layout, module) = {
            let objs = self.objs.lock().unwrap();
            (
                desc.layout
                    .and_then(|l| objs.pipeline_layouts.get(&l.into_raw()).copied()),
                objs.shader_modules.get(&desc.stage.module.into_raw()).copied(),
            )
        };
        let Some(module) = module else {
            return;
        };
        let consts = constants(&desc.stage);
        let mut d: WGPUComputePipelineDescriptor = zeroed();
        d.label = opt_sv(&desc.label);
        d.layout = layout.map(|l| l.ptr()).unwrap_or(std::ptr::null_mut());
        d.compute.module = module.ptr();
        d.compute.entryPoint = opt_sv(&desc.stage.entry_point);
        d.compute.constantCount = consts.entries.len();
        d.compute.constants = consts.entries.as_ptr();

        if is_async {
            struct Ctx {
                events: Arc<Events>,
                id: id::ComputePipelineId,
                server: *const DawnServer,
            }
            unsafe extern "C" fn cb(
                status: WGPUCreatePipelineAsyncStatus,
                pipeline: WGPUComputePipeline,
                message: WGPUStringView,
                userdata1: *mut c_void,
                _u2: *mut c_void,
            ) {
                let ctx = Box::from_raw(userdata1 as *mut Ctx);
                let error = if status == WGPUCreatePipelineAsyncStatus_Success {
                    if let Some(h) = H::from_ptr(pipeline) {
                        (*ctx.server)
                            .objs
                            .lock()
                            .unwrap()
                            .compute_pipelines
                            .insert(ctx.id.into_raw(), h);
                    }
                    None
                } else {
                    Some((
                        status == WGPUCreatePipelineAsyncStatus_ValidationError,
                        sv_to_string(&message),
                    ))
                };
                ctx.events
                    .push(Event::Pipeline(PipelineEvent::Compute(ctx.id, error)));
            }
            let ctx = Box::into_raw(Box::new(Ctx {
                events: self.events.clone(),
                id,
                server: self as *const DawnServer,
            }));
            self.events.expect();
            unsafe {
                let info = WGPUCreateComputePipelineAsyncCallbackInfo {
                    nextInChain: std::ptr::null_mut(),
                    mode: WGPUCallbackMode_AllowSpontaneous,
                    callback: Some(cb),
                    userdata1: ctx as *mut c_void,
                    userdata2: std::ptr::null_mut(),
                };
                dawn!(self, deviceCreateComputePipelineAsync(device.ptr(), &d, info));
            }
        } else {
            let handle = unsafe { dawn!(self, deviceCreateComputePipeline(device.ptr(), &d)) };
            if let Some(h) = H::from_ptr(handle) {
                self.objs
                    .lock()
                    .unwrap()
                    .compute_pipelines
                    .insert(id.into_raw(), h);
            }
        }
    }

    pub fn create_render_pipeline(
        &self,
        device_id: id::DeviceId,
        id: id::RenderPipelineId,
        desc: &RenderPipelineDescriptor<'_>,
        is_async: bool,
    ) {
        let Some(device) = self.dev(device_id) else { return };
        let objs = self.objs.lock().unwrap();
        let layout = desc
            .layout
            .and_then(|l| objs.pipeline_layouts.get(&l.into_raw()).copied());
        let Some(vertex_module) = objs
            .shader_modules
            .get(&desc.vertex.stage.module.into_raw())
            .copied()
        else {
            return;
        };
        let fragment_module = desc.fragment.as_ref().and_then(|f| {
            objs.shader_modules.get(&f.stage.module.into_raw()).copied()
        });
        drop(objs);

        let vconsts = constants(&desc.vertex.stage);
        let attributes: Vec<Vec<WGPUVertexAttribute>> = desc
            .vertex
            .buffers
            .iter()
            .map(|b| {
                b.as_ref()
                    .map(|b| {
                        b.attributes
                            .iter()
                            .map(|a| WGPUVertexAttribute {
                                nextInChain: std::ptr::null_mut(),
                                format: vertex_format(a.format),
                                offset: a.offset,
                                shaderLocation: a.shader_location,
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            })
            .collect();
        let buffers: Vec<WGPUVertexBufferLayout> = desc
            .vertex
            .buffers
            .iter()
            .zip(attributes.iter())
            .map(|(b, attrs)| {
                let mut out: WGPUVertexBufferLayout = zeroed();
                match b {
                    Some(b) => {
                        out.stepMode = vertex_step_mode(b.step_mode);
                        out.arrayStride = b.array_stride;
                        out.attributeCount = attrs.len();
                        out.attributes = attrs.as_ptr();
                    }
                    None => {
                        out.stepMode = WGPUVertexStepMode_Undefined;
                    }
                }
                out
            })
            .collect();

        let fconsts = desc.fragment.as_ref().map(|f| constants(&f.stage));
        let blends: Vec<Option<WGPUBlendState>> = desc
            .fragment
            .iter()
            .flat_map(|f| f.targets.iter())
            .map(|t| {
                t.as_ref().and_then(|t| {
                    t.blend.map(|b| WGPUBlendState {
                        color: blend_component(&b.color),
                        alpha: blend_component(&b.alpha),
                    })
                })
            })
            .collect();
        let targets: Vec<WGPUColorTargetState> = desc
            .fragment
            .iter()
            .flat_map(|f| f.targets.iter())
            .zip(blends.iter())
            .map(|(t, blend)| {
                let mut out: WGPUColorTargetState = zeroed();
                if let Some(t) = t {
                    out.format = texture_format(t.format);
                    out.writeMask = t.write_mask.bits() as u64;
                    out.blend = blend
                        .as_ref()
                        .map(|b| b as *const WGPUBlendState)
                        .unwrap_or(std::ptr::null());
                }
                out
            })
            .collect();
        let mut fragment: WGPUFragmentState = zeroed();
        if let (Some(f), Some(m)) = (desc.fragment.as_ref(), fragment_module) {
            fragment.module = m.ptr();
            fragment.entryPoint = opt_sv(&f.stage.entry_point);
            let fc = fconsts.as_ref().unwrap();
            fragment.constantCount = fc.entries.len();
            fragment.constants = fc.entries.as_ptr();
            fragment.targetCount = targets.len();
            fragment.targets = targets.as_ptr();
        }

        let depth_stencil = desc.depth_stencil.as_ref().map(|ds| {
            let mut out: WGPUDepthStencilState = zeroed();
            out.format = texture_format(ds.format);
            out.depthWriteEnabled = match ds.depth_write_enabled {
                Some(true) => WGPUOptionalBool_True,
                Some(false) => WGPUOptionalBool_False,
                None => WGPUOptionalBool_Undefined,
            };
            out.depthCompare = ds
                .depth_compare
                .map(compare_function)
                .unwrap_or(WGPUCompareFunction_Undefined);
            out.stencilFront = stencil_face(&ds.stencil.front);
            out.stencilBack = stencil_face(&ds.stencil.back);
            out.stencilReadMask = ds.stencil.read_mask;
            out.stencilWriteMask = ds.stencil.write_mask;
            out.depthBias = ds.bias.constant;
            out.depthBiasSlopeScale = ds.bias.slope_scale;
            out.depthBiasClamp = ds.bias.clamp;
            out
        });

        let mut d: WGPURenderPipelineDescriptor = zeroed();
        d.label = opt_sv(&desc.label);
        d.layout = layout.map(|l| l.ptr()).unwrap_or(std::ptr::null_mut());
        d.vertex.module = vertex_module.ptr();
        d.vertex.entryPoint = opt_sv(&desc.vertex.stage.entry_point);
        d.vertex.constantCount = vconsts.entries.len();
        d.vertex.constants = vconsts.entries.as_ptr();
        d.vertex.bufferCount = buffers.len();
        d.vertex.buffers = buffers.as_ptr();
        d.primitive.topology = primitive_topology(desc.primitive.topology);
        d.primitive.stripIndexFormat = desc
            .primitive
            .strip_index_format
            .map(index_format)
            .unwrap_or(WGPUIndexFormat_Undefined);
        d.primitive.frontFace = front_face(desc.primitive.front_face);
        d.primitive.cullMode = match desc.primitive.cull_mode {
            None => WGPUCullMode_None,
            Some(f) => cull_mode_face(f),
        };
        d.primitive.unclippedDepth = desc.primitive.unclipped_depth as u32;
        d.depthStencil = depth_stencil
            .as_ref()
            .map(|d| d as *const WGPUDepthStencilState)
            .unwrap_or(std::ptr::null());
        d.multisample.count = desc.multisample.count;
        d.multisample.mask = desc.multisample.mask as u32;
        d.multisample.alphaToCoverageEnabled = desc.multisample.alpha_to_coverage_enabled as u32;
        d.fragment = if fragment_module.is_some() {
            &fragment as *const WGPUFragmentState
        } else {
            std::ptr::null()
        };

        if is_async {
            struct Ctx {
                events: Arc<Events>,
                id: id::RenderPipelineId,
                server: *const DawnServer,
            }
            unsafe extern "C" fn cb(
                status: WGPUCreatePipelineAsyncStatus,
                pipeline: WGPURenderPipeline,
                message: WGPUStringView,
                userdata1: *mut c_void,
                _u2: *mut c_void,
            ) {
                let ctx = Box::from_raw(userdata1 as *mut Ctx);
                let error = if status == WGPUCreatePipelineAsyncStatus_Success {
                    if let Some(h) = H::from_ptr(pipeline) {
                        (*ctx.server)
                            .objs
                            .lock()
                            .unwrap()
                            .render_pipelines
                            .insert(ctx.id.into_raw(), h);
                    }
                    None
                } else {
                    Some((
                        status == WGPUCreatePipelineAsyncStatus_ValidationError,
                        sv_to_string(&message),
                    ))
                };
                ctx.events
                    .push(Event::Pipeline(PipelineEvent::Render(ctx.id, error)));
            }
            let ctx = Box::into_raw(Box::new(Ctx {
                events: self.events.clone(),
                id,
                server: self as *const DawnServer,
            }));
            self.events.expect();
            unsafe {
                let info = WGPUCreateRenderPipelineAsyncCallbackInfo {
                    nextInChain: std::ptr::null_mut(),
                    mode: WGPUCallbackMode_AllowSpontaneous,
                    callback: Some(cb),
                    userdata1: ctx as *mut c_void,
                    userdata2: std::ptr::null_mut(),
                };
                dawn!(self, deviceCreateRenderPipelineAsync(device.ptr(), &d, info));
            }
        } else {
            let handle = unsafe { dawn!(self, deviceCreateRenderPipeline(device.ptr(), &d)) };
            if let Some(h) = H::from_ptr(handle) {
                self.objs
                    .lock()
                    .unwrap()
                    .render_pipelines
                    .insert(id.into_raw(), h);
            }
        }
    }

    pub fn pipeline_get_bind_group_layout(
        &self,
        compute: bool,
        pipeline_raw: id::RawId,
        index: u32,
        bgl_id: id::BindGroupLayoutId,
    ) {
        let handle = {
            let objs = self.objs.lock().unwrap();
            if compute {
                objs.compute_pipelines.get(&pipeline_raw).copied()
            } else {
                objs.render_pipelines.get(&pipeline_raw).copied()
            }
        };
        let Some(p) = handle else { return };
        let bgl = unsafe {
            if compute {
                dawn!(self, computePipelineGetBindGroupLayout(p.ptr(), index))
            } else {
                dawn!(self, renderPipelineGetBindGroupLayout(p.ptr(), index))
            }
        };
        if let Some(h) = H::from_ptr(bgl) {
            self.objs
                .lock()
                .unwrap()
                .bind_group_layouts
                .insert(bgl_id.into_raw(), h);
        }
    }

    // ---- Query sets -----------------------------------------------------

    pub fn create_query_set(
        &self,
        device_id: id::DeviceId,
        id: id::QuerySetId,
        desc: &QuerySetDescriptor<'_>,
    ) {
        let Some(device) = self.dev(device_id) else { return };
        let mut d: WGPUQuerySetDescriptor = zeroed();
        d.label = opt_sv(&desc.label);
        d.type_ = match desc.ty {
            wgt::QueryType::Timestamp => WGPUQueryType_Timestamp,
            _ => WGPUQueryType_Occlusion,
        };
        d.count = desc.count;
        let handle = unsafe { dawn!(self, deviceCreateQuerySet(device.ptr(), &d)) };
        if let Some(h) = H::from_ptr(handle) {
            self.objs.lock().unwrap().query_sets.insert(id.into_raw(), h);
        }
    }
}

fn blend_component(c: &wgt::BlendComponent) -> WGPUBlendComponent {
    WGPUBlendComponent {
        operation: blend_operation(c.operation),
        srcFactor: blend_factor(c.src_factor),
        dstFactor: blend_factor(c.dst_factor),
    }
}

fn stencil_face(s: &wgt::StencilFaceState) -> WGPUStencilFaceState {
    WGPUStencilFaceState {
        compare: compare_function(s.compare),
        failOp: stencil_operation(s.fail_op),
        depthFailOp: stencil_operation(s.depth_fail_op),
        passOp: stencil_operation(s.pass_op),
    }
}

/// Removes an object from a table and releases it with the given proc.
macro_rules! remove_fn {
    ($name:ident, $table:ident, $id:ty, $release:ident) => {
        impl DawnServer {
            pub fn $name(&self, id: $id) {
                let h = self.objs.lock().unwrap().$table.remove(&id.into_raw());
                if let Some(h) = h {
                    unsafe {
                        dawn!(self, $release(h.ptr()));
                    }
                }
            }
        }
    };
}

remove_fn!(sampler_remove, samplers, id::SamplerId, samplerRelease);
remove_fn!(bind_group_layout_remove, bind_group_layouts, id::BindGroupLayoutId, bindGroupLayoutRelease);
remove_fn!(pipeline_layout_remove, pipeline_layouts, id::PipelineLayoutId, pipelineLayoutRelease);
remove_fn!(bind_group_remove, bind_groups, id::BindGroupId, bindGroupRelease);
remove_fn!(shader_module_remove, shader_modules, id::ShaderModuleId, shaderModuleRelease);
remove_fn!(compute_pipeline_remove, compute_pipelines, id::ComputePipelineId, computePipelineRelease);
remove_fn!(render_pipeline_remove, render_pipelines, id::RenderPipelineId, renderPipelineRelease);
remove_fn!(command_encoder_remove, command_encoders, id::CommandEncoderId, commandEncoderRelease);
remove_fn!(command_buffer_remove, command_buffers, id::CommandBufferId, commandBufferRelease);
remove_fn!(render_pass_remove, render_pass_encoders, id::RenderPassEncoderId, renderPassEncoderRelease);
remove_fn!(compute_pass_remove, compute_pass_encoders, id::ComputePassEncoderId, computePassEncoderRelease);
remove_fn!(render_bundle_encoder_remove, render_bundle_encoders, id::RenderBundleEncoderId, renderBundleEncoderRelease);
remove_fn!(render_bundle_remove, render_bundles, id::RenderBundleId, renderBundleRelease);
remove_fn!(query_set_remove, query_sets, id::QuerySetId, querySetRelease);
remove_fn!(adapter_remove, adapters, id::AdapterId, adapterRelease);

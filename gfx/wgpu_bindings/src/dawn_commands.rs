/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Command encoding, queue operations and message dispatch for the Dawn-backed
//! server.

use std::ffi::c_void;

use wgpu_core_remote_types::encoders::{
    BindingCommand, CommandEncoderCommand, ComputePassEncoderCommand, DebugCommand,
    LoadOp, RenderBundleEncoderCommand, RenderBundleEncoderDescriptor, RenderCommand,
    RenderPassDescriptor, RenderPassEncoderCommand, TexelCopyTextureInfo,
};
use wgpu_core_remote_types::id;

use crate::dawn_server::*;
use crate::dawn_sys::*;
use crate::server::Global;
use crate::{
    BufferMapResult, DeviceAction, FfiErrorFilter, FfiPopErrorScopeResultType, Message,
    QueueWriteAction, QueueWriteDataSource, ServerMessage, TextureAction,
};

const MAX_BUFFER_SIZE: u64 = 1 << 53;

fn color(c: &wgt::Color) -> WGPUColor {
    WGPUColor {
        r: c.r,
        g: c.g,
        b: c.b,
        a: c.a,
    }
}

fn load_op(op: &LoadOp<wgt::Color>) -> (u32, WGPUColor) {
    match op {
        LoadOp::Clear(c) => (WGPULoadOp_Clear, color(c)),
        LoadOp::Load => (WGPULoadOp_Load, WGPUColor { r: 0.0, g: 0.0, b: 0.0, a: 0.0 }),
    }
}

impl DawnServer {
    fn buf(&self, id: id::BufferId) -> *mut c_void {
        lookup!(self, buffers, id).map(|h| h.ptr()).unwrap_or(std::ptr::null_mut())
    }

    fn texture_view_handle(&self, id: id::TextureViewId) -> *mut c_void {
        lookup!(self, texture_views, id)
            .map(|h| h.ptr())
            .unwrap_or(std::ptr::null_mut())
    }

    fn query_set_handle(&self, id: id::QuerySetId) -> *mut c_void {
        lookup!(self, query_sets, id)
            .map(|h| h.ptr())
            .unwrap_or(std::ptr::null_mut())
    }

    fn texel_copy_texture(&self, info: &TexelCopyTextureInfo) -> WGPUTexelCopyTextureInfo {
        WGPUTexelCopyTextureInfo {
            texture: lookup!(self, textures, info.texture)
                .map(|h| h.ptr())
                .unwrap_or(std::ptr::null_mut()),
            mipLevel: info.mip_level,
            origin: WGPUOrigin3D {
                x: info.origin.x,
                y: info.origin.y,
                z: info.origin.z,
            },
            aspect: texture_aspect(info.aspect),
        }
    }

    fn texel_copy_buffer(&self, info: &wgt::TexelCopyBufferInfo<id::BufferId>) -> WGPUTexelCopyBufferInfo {
        WGPUTexelCopyBufferInfo {
            layout: WGPUTexelCopyBufferLayout {
                offset: info.layout.offset,
                bytesPerRow: info.layout.bytes_per_row.unwrap_or(UNDEFINED_U32),
                rowsPerImage: info.layout.rows_per_image.unwrap_or(UNDEFINED_U32),
            },
            buffer: self.buf(info.buffer),
        }
    }

    pub fn create_command_encoder(
        &self,
        device_id: id::DeviceId,
        id: id::CommandEncoderId,
        label: &Option<std::borrow::Cow<'_, str>>,
    ) {
        let Some(device) = self.device(device_id) else { return };
        let mut d: WGPUCommandEncoderDescriptor = zeroed();
        d.label = opt_sv(label);
        let handle = unsafe { dawn!(self, deviceCreateCommandEncoder(device.ptr(), &d)) };
        if let Some(h) = H::from_ptr(handle) {
            self.objs
                .lock()
                .unwrap()
                .command_encoders
                .insert(id.into_raw(), h);
        }
    }

    pub fn create_render_bundle_encoder(
        &self,
        device_id: id::DeviceId,
        id: id::RenderBundleEncoderId,
        desc: &RenderBundleEncoderDescriptor<'_>,
    ) {
        let Some(device) = self.device(device_id) else { return };
        let formats: Vec<u32> = desc
            .color_formats
            .iter()
            .map(|f| f.map(texture_format).unwrap_or(0))
            .collect();
        let mut d: WGPURenderBundleEncoderDescriptor = zeroed();
        d.label = opt_sv(&desc.label);
        d.colorFormatCount = formats.len();
        d.colorFormats = formats.as_ptr();
        if let Some(ds) = &desc.depth_stencil {
            d.depthStencilFormat = texture_format(ds.format);
            d.depthReadOnly = ds.depth_read_only as u32;
            d.stencilReadOnly = ds.stencil_read_only as u32;
        }
        d.sampleCount = desc.sample_count;
        let handle = unsafe { dawn!(self, deviceCreateRenderBundleEncoder(device.ptr(), &d)) };
        if let Some(h) = H::from_ptr(handle) {
            self.objs
                .lock()
                .unwrap()
                .render_bundle_encoders
                .insert(id.into_raw(), h);
        }
    }

    pub fn command_encoder_command(&self, id: id::CommandEncoderId, cmd: CommandEncoderCommand<'_>) {
        let Some(enc) = lookup!(self, command_encoders, id) else { return };
        let enc = enc.ptr();
        unsafe {
            match cmd {
                CommandEncoderCommand::BeginRenderPass {
                    desc,
                    render_pass_encoder_id,
                } => self.begin_render_pass(enc, &desc, render_pass_encoder_id),
                CommandEncoderCommand::BeginComputePass {
                    desc,
                    compute_pass_encoder_id,
                } => {
                    let ts = desc.timestamp_writes.as_ref().map(|t| WGPUPassTimestampWrites {
                        nextInChain: std::ptr::null_mut(),
                        querySet: self.query_set_handle(t.query_set),
                        beginningOfPassWriteIndex: t
                            .beginning_of_pass_write_index
                            .to_std()
                            .unwrap_or(UNDEFINED_U32),
                        endOfPassWriteIndex: t
                            .end_of_pass_write_index
                            .to_std()
                            .unwrap_or(UNDEFINED_U32),
                    });
                    let mut d: WGPUComputePassDescriptor = zeroed();
                    d.label = opt_sv(&desc.label);
                    d.timestampWrites = ts
                        .as_ref()
                        .map(|t| t as *const WGPUPassTimestampWrites)
                        .unwrap_or(std::ptr::null());
                    let pass = dawn!(self, commandEncoderBeginComputePass(enc, &d));
                    if let Some(h) = H::from_ptr(pass) {
                        self.objs
                            .lock()
                            .unwrap()
                            .compute_pass_encoders
                            .insert(compute_pass_encoder_id.into_raw(), h);
                    }
                }
                CommandEncoderCommand::CopyBufferToBuffer {
                    source,
                    source_offset,
                    destination,
                    destination_offset,
                    size,
                } => {
                    dawn!(
                        self,
                        commandEncoderCopyBufferToBuffer(
                            enc,
                            self.buf(source),
                            source_offset,
                            self.buf(destination),
                            destination_offset,
                            size.unwrap_or(WHOLE_SIZE)
                        )
                    );
                }
                CommandEncoderCommand::CopyBufferToTexture {
                    source,
                    destination,
                    copy_size,
                } => {
                    let s = self.texel_copy_buffer(&source);
                    let d = self.texel_copy_texture(&destination);
                    let e = extent3(&copy_size);
                    dawn!(self, commandEncoderCopyBufferToTexture(enc, &s, &d, &e));
                }
                CommandEncoderCommand::CopyTextureToBuffer {
                    source,
                    destination,
                    copy_size,
                } => {
                    let s = self.texel_copy_texture(&source);
                    let d = self.texel_copy_buffer(&destination);
                    let e = extent3(&copy_size);
                    dawn!(self, commandEncoderCopyTextureToBuffer(enc, &s, &d, &e));
                }
                CommandEncoderCommand::CopyTextureToTexture {
                    source,
                    destination,
                    copy_size,
                } => {
                    let s = self.texel_copy_texture(&source);
                    let d = self.texel_copy_texture(&destination);
                    let e = extent3(&copy_size);
                    dawn!(self, commandEncoderCopyTextureToTexture(enc, &s, &d, &e));
                }
                CommandEncoderCommand::ClearBuffer {
                    buffer,
                    offset,
                    size,
                } => {
                    dawn!(
                        self,
                        commandEncoderClearBuffer(
                            enc,
                            self.buf(buffer),
                            offset,
                            size.unwrap_or(WHOLE_SIZE)
                        )
                    );
                }
                CommandEncoderCommand::ResolveQuerySet {
                    query_set,
                    first_query,
                    query_count,
                    destination,
                    destination_offset,
                } => {
                    dawn!(
                        self,
                        commandEncoderResolveQuerySet(
                            enc,
                            self.query_set_handle(query_set),
                            first_query,
                            query_count,
                            self.buf(destination),
                            destination_offset
                        )
                    );
                }
                CommandEncoderCommand::DebugCommand(c) => match c {
                    DebugCommand::PushDebugGroup(s) => {
                        dawn!(self, commandEncoderPushDebugGroup(enc, sv(&s)))
                    }
                    DebugCommand::PopDebugGroup => dawn!(self, commandEncoderPopDebugGroup(enc)),
                    DebugCommand::InsertDebugMarker(s) => {
                        dawn!(self, commandEncoderInsertDebugMarker(enc, sv(&s)))
                    }
                },
                CommandEncoderCommand::Finish {
                    desc,
                    command_buffer_id,
                } => {
                    let mut d: WGPUCommandBufferDescriptor = zeroed();
                    d.label = opt_sv(&desc.label);
                    let cb = dawn!(self, commandEncoderFinish(enc, &d));
                    if let Some(h) = H::from_ptr(cb) {
                        self.objs
                            .lock()
                            .unwrap()
                            .command_buffers
                            .insert(command_buffer_id.into_raw(), h);
                    }
                }
            }
        }
    }

    unsafe fn begin_render_pass(
        &self,
        enc: *mut c_void,
        desc: &RenderPassDescriptor<'_>,
        pass_id: id::RenderPassEncoderId,
    ) {
        let colors: Vec<WGPURenderPassColorAttachment> = desc
            .color_attachments
            .iter()
            .map(|a| {
                let mut out: WGPURenderPassColorAttachment = zeroed();
                match a {
                    Some(a) => {
                        out.view = self.texture_view_handle(a.view);
                        out.depthSlice = a.depth_slice.to_std().unwrap_or(UNDEFINED_U32);
                        out.resolveTarget = a
                            .resolve_target
                            .map(|r| self.texture_view_handle(r))
                            .unwrap_or(std::ptr::null_mut());
                        let (op, clear) = load_op(&a.load_op);
                        out.loadOp = op;
                        out.clearValue = clear;
                        out.storeOp = store_op(a.store_op);
                    }
                    None => {
                        out.depthSlice = UNDEFINED_U32;
                    }
                }
                out
            })
            .collect();
        let depth_stencil = desc.depth_stencil_attachment.as_ref().map(|a| {
            let mut out: WGPURenderPassDepthStencilAttachment = zeroed();
            out.view = self.texture_view_handle(a.view);
            out.depthReadOnly = a.depth.read_only as u32;
            out.stencilReadOnly = a.stencil.read_only as u32;
            if let Some(op) = a.depth.load_op.to_std() {
                match op {
                    LoadOp::Clear(v) => {
                        out.depthLoadOp = WGPULoadOp_Clear;
                        out.depthClearValue = v.to_std().unwrap_or(0.0);
                    }
                    LoadOp::Load => out.depthLoadOp = WGPULoadOp_Load,
                }
            }
            if let Some(op) = a.depth.store_op.to_std() {
                out.depthStoreOp = store_op(op);
            }
            if let Some(op) = a.stencil.load_op.to_std() {
                match op {
                    LoadOp::Clear(v) => {
                        out.stencilLoadOp = WGPULoadOp_Clear;
                        out.stencilClearValue = v.to_std().unwrap_or(0);
                    }
                    LoadOp::Load => out.stencilLoadOp = WGPULoadOp_Load,
                }
            }
            if let Some(op) = a.stencil.store_op.to_std() {
                out.stencilStoreOp = store_op(op);
            }
            out
        });
        let ts = desc.timestamp_writes.as_ref().map(|t| WGPUPassTimestampWrites {
            nextInChain: std::ptr::null_mut(),
            querySet: self.query_set_handle(t.query_set),
            beginningOfPassWriteIndex: t.beginning_of_pass_write_index.to_std().unwrap_or(UNDEFINED_U32),
            endOfPassWriteIndex: t.end_of_pass_write_index.to_std().unwrap_or(UNDEFINED_U32),
        });
        let mut d: WGPURenderPassDescriptor = zeroed();
        d.label = opt_sv(&desc.label);
        d.colorAttachmentCount = colors.len();
        d.colorAttachments = colors.as_ptr();
        d.depthStencilAttachment = depth_stencil
            .as_ref()
            .map(|d| d as *const WGPURenderPassDepthStencilAttachment)
            .unwrap_or(std::ptr::null());
        d.occlusionQuerySet = desc
            .occlusion_query_set
            .map(|q| self.query_set_handle(q))
            .unwrap_or(std::ptr::null_mut());
        d.timestampWrites = ts
            .as_ref()
            .map(|t| t as *const WGPUPassTimestampWrites)
            .unwrap_or(std::ptr::null());
        let pass = dawn!(self, commandEncoderBeginRenderPass(enc, &d));
        if let Some(h) = H::from_ptr(pass) {
            self.objs
                .lock()
                .unwrap()
                .render_pass_encoders
                .insert(pass_id.into_raw(), h);
        }
    }

    fn bind_group_handle(&self, id: Option<id::BindGroupId>) -> *mut c_void {
        id.and_then(|id| lookup!(self, bind_groups, id))
            .map(|h| h.ptr())
            .unwrap_or(std::ptr::null_mut())
    }

    pub fn compute_pass_command(&self, id: id::ComputePassEncoderId, cmd: ComputePassEncoderCommand) {
        let Some(pass) = lookup!(self, compute_pass_encoders, id) else { return };
        let pass = pass.ptr();
        unsafe {
            match cmd {
                ComputePassEncoderCommand::BindingCommand(BindingCommand::SetBindGroup {
                    index,
                    bind_group,
                    dynamic_offsets,
                }) => {
                    dawn!(
                        self,
                        computePassEncoderSetBindGroup(
                            pass,
                            index,
                            self.bind_group_handle(bind_group),
                            dynamic_offsets.len(),
                            dynamic_offsets.as_ptr()
                        )
                    );
                }
                ComputePassEncoderCommand::BindingCommand(BindingCommand::SetImmediates {
                    range_offset,
                    data,
                }) => {
                    dawn!(
                        self,
                        computePassEncoderSetImmediates(
                            pass,
                            range_offset,
                            data.as_ptr() as *const c_void,
                            data.len()
                        )
                    );
                }
                ComputePassEncoderCommand::SetPipeline(p) => {
                    if let Some(p) = lookup!(self, compute_pipelines, p) {
                        dawn!(self, computePassEncoderSetPipeline(pass, p.ptr()));
                    }
                }
                ComputePassEncoderCommand::DispatchWorkgroups {
                    workgroup_count_x,
                    workgroup_count_y,
                    workgroup_count_z,
                } => {
                    dawn!(
                        self,
                        computePassEncoderDispatchWorkgroups(
                            pass,
                            workgroup_count_x,
                            workgroup_count_y,
                            workgroup_count_z
                        )
                    );
                }
                ComputePassEncoderCommand::DispatchWorkgroupsIndirect {
                    indirect_buffer,
                    indirect_offset,
                } => {
                    dawn!(
                        self,
                        computePassEncoderDispatchWorkgroupsIndirect(
                            pass,
                            self.buf(indirect_buffer),
                            indirect_offset
                        )
                    );
                }
                ComputePassEncoderCommand::DebugCommand(c) => match c {
                    DebugCommand::PushDebugGroup(s) => {
                        dawn!(self, computePassEncoderPushDebugGroup(pass, sv(&s)))
                    }
                    DebugCommand::PopDebugGroup => {
                        dawn!(self, computePassEncoderPopDebugGroup(pass))
                    }
                    DebugCommand::InsertDebugMarker(s) => {
                        dawn!(self, computePassEncoderInsertDebugMarker(pass, sv(&s)))
                    }
                },
                ComputePassEncoderCommand::End => {
                    dawn!(self, computePassEncoderEnd(pass));
                }
            }
        }
    }

    pub fn render_pass_command(&self, id: id::RenderPassEncoderId, cmd: RenderPassEncoderCommand) {
        let Some(pass) = lookup!(self, render_pass_encoders, id) else { return };
        let pass = pass.ptr();
        unsafe {
            match cmd {
                RenderPassEncoderCommand::SetViewport { x, y, width, height, min_depth, max_depth } => {
                    dawn!(self, renderPassEncoderSetViewport(pass, x, y, width, height, min_depth, max_depth));
                }
                RenderPassEncoderCommand::SetScissorRect { x, y, width, height } => {
                    dawn!(self, renderPassEncoderSetScissorRect(pass, x, y, width, height));
                }
                RenderPassEncoderCommand::SetBlendConstant(c) => {
                    let c = color(&c);
                    dawn!(self, renderPassEncoderSetBlendConstant(pass, &c));
                }
                RenderPassEncoderCommand::SetStencilReference(r) => {
                    dawn!(self, renderPassEncoderSetStencilReference(pass, r));
                }
                RenderPassEncoderCommand::BeginOcclusionQuery(i) => {
                    dawn!(self, renderPassEncoderBeginOcclusionQuery(pass, i));
                }
                RenderPassEncoderCommand::EndOcclusionQuery => {
                    dawn!(self, renderPassEncoderEndOcclusionQuery(pass));
                }
                RenderPassEncoderCommand::ExecuteBundles(bundles) => {
                    let handles: Vec<*mut c_void> = bundles
                        .iter()
                        .filter_map(|b| lookup!(self, render_bundles, *b))
                        .map(|h| h.ptr())
                        .collect();
                    dawn!(self, renderPassEncoderExecuteBundles(pass, handles.len(), handles.as_ptr()));
                }
                RenderPassEncoderCommand::BindingCommand(BindingCommand::SetBindGroup {
                    index,
                    bind_group,
                    dynamic_offsets,
                }) => {
                    dawn!(
                        self,
                        renderPassEncoderSetBindGroup(
                            pass,
                            index,
                            self.bind_group_handle(bind_group),
                            dynamic_offsets.len(),
                            dynamic_offsets.as_ptr()
                        )
                    );
                }
                RenderPassEncoderCommand::BindingCommand(BindingCommand::SetImmediates {
                    range_offset,
                    data,
                }) => {
                    dawn!(
                        self,
                        renderPassEncoderSetImmediates(
                            pass,
                            range_offset,
                            data.as_ptr() as *const c_void,
                            data.len()
                        )
                    );
                }
                RenderPassEncoderCommand::RenderCommand(rc) => self.render_command(
                    RenderTarget::Pass(pass),
                    rc,
                ),
                RenderPassEncoderCommand::DebugCommand(c) => match c {
                    DebugCommand::PushDebugGroup(s) => {
                        dawn!(self, renderPassEncoderPushDebugGroup(pass, sv(&s)))
                    }
                    DebugCommand::PopDebugGroup => {
                        dawn!(self, renderPassEncoderPopDebugGroup(pass))
                    }
                    DebugCommand::InsertDebugMarker(s) => {
                        dawn!(self, renderPassEncoderInsertDebugMarker(pass, sv(&s)))
                    }
                },
                RenderPassEncoderCommand::End => {
                    dawn!(self, renderPassEncoderEnd(pass));
                }
            }
        }
    }

    pub fn render_bundle_encoder_command(
        &self,
        id: id::RenderBundleEncoderId,
        cmd: RenderBundleEncoderCommand<'_>,
    ) {
        let Some(enc) = lookup!(self, render_bundle_encoders, id) else { return };
        let enc = enc.ptr();
        unsafe {
            match cmd {
                RenderBundleEncoderCommand::BindingCommand(BindingCommand::SetBindGroup {
                    index,
                    bind_group,
                    dynamic_offsets,
                }) => {
                    dawn!(
                        self,
                        renderBundleEncoderSetBindGroup(
                            enc,
                            index,
                            self.bind_group_handle(bind_group),
                            dynamic_offsets.len(),
                            dynamic_offsets.as_ptr()
                        )
                    );
                }
                RenderBundleEncoderCommand::BindingCommand(BindingCommand::SetImmediates {
                    range_offset,
                    data,
                }) => {
                    dawn!(
                        self,
                        renderBundleEncoderSetImmediates(
                            enc,
                            range_offset,
                            data.as_ptr() as *const c_void,
                            data.len()
                        )
                    );
                }
                RenderBundleEncoderCommand::RenderCommand(rc) => {
                    self.render_command(RenderTarget::Bundle(enc), rc)
                }
                RenderBundleEncoderCommand::DebugCommand(c) => match c {
                    DebugCommand::PushDebugGroup(s) => {
                        dawn!(self, renderBundleEncoderPushDebugGroup(enc, sv(&s)))
                    }
                    DebugCommand::PopDebugGroup => {
                        dawn!(self, renderBundleEncoderPopDebugGroup(enc))
                    }
                    DebugCommand::InsertDebugMarker(s) => {
                        dawn!(self, renderBundleEncoderInsertDebugMarker(enc, sv(&s)))
                    }
                },
                RenderBundleEncoderCommand::Finish {
                    desc,
                    render_bundle_id,
                } => {
                    let mut d: WGPURenderBundleDescriptor = zeroed();
                    d.label = opt_sv(&desc.label);
                    let bundle = dawn!(self, renderBundleEncoderFinish(enc, &d));
                    if let Some(h) = H::from_ptr(bundle) {
                        self.objs
                            .lock()
                            .unwrap()
                            .render_bundles
                            .insert(render_bundle_id.into_raw(), h);
                    }
                }
            }
        }
    }

    unsafe fn render_command(&self, target: RenderTarget, cmd: RenderCommand) {
        macro_rules! both {
            ($pass_fn:ident, $bundle_fn:ident, $($arg:expr),*) => {
                match target {
                    RenderTarget::Pass(p) => dawn!(self, $pass_fn(p, $($arg),*)),
                    RenderTarget::Bundle(b) => dawn!(self, $bundle_fn(b, $($arg),*)),
                }
            };
        }
        match cmd {
            RenderCommand::SetPipeline(p) => {
                if let Some(p) = lookup!(self, render_pipelines, p) {
                    both!(renderPassEncoderSetPipeline, renderBundleEncoderSetPipeline, p.ptr());
                }
            }
            RenderCommand::SetIndexBuffer { buffer, index_format: f, offset, size } => {
                both!(
                    renderPassEncoderSetIndexBuffer,
                    renderBundleEncoderSetIndexBuffer,
                    self.buf(buffer),
                    index_format(f),
                    offset,
                    size.unwrap_or(WHOLE_SIZE)
                );
            }
            RenderCommand::SetVertexBuffer { slot, buffer, offset, size } => {
                let b = buffer.map(|b| self.buf(b)).unwrap_or(std::ptr::null_mut());
                both!(
                    renderPassEncoderSetVertexBuffer,
                    renderBundleEncoderSetVertexBuffer,
                    slot,
                    b,
                    offset,
                    size.unwrap_or(WHOLE_SIZE)
                );
            }
            RenderCommand::Draw { vertex_count, instance_count, first_vertex, first_instance } => {
                both!(
                    renderPassEncoderDraw,
                    renderBundleEncoderDraw,
                    vertex_count,
                    instance_count,
                    first_vertex,
                    first_instance
                );
            }
            RenderCommand::DrawIndexed {
                index_count,
                instance_count,
                first_index,
                base_vertex,
                first_instance,
            } => {
                both!(
                    renderPassEncoderDrawIndexed,
                    renderBundleEncoderDrawIndexed,
                    index_count,
                    instance_count,
                    first_index,
                    base_vertex,
                    first_instance
                );
            }
            RenderCommand::DrawIndirect { indirect_buffer, indirect_offset } => {
                both!(
                    renderPassEncoderDrawIndirect,
                    renderBundleEncoderDrawIndirect,
                    self.buf(indirect_buffer),
                    indirect_offset
                );
            }
            RenderCommand::DrawIndexedIndirect { indirect_buffer, indirect_offset } => {
                both!(
                    renderPassEncoderDrawIndexedIndirect,
                    renderBundleEncoderDrawIndexedIndirect,
                    self.buf(indirect_buffer),
                    indirect_offset
                );
            }
        }
    }

    // ---- Queue ----------------------------------------------------------

    pub fn queue_write_buffer(
        &self,
        queue_id: id::QueueId,
        dst: id::BufferId,
        offset: u64,
        data: &[u8],
    ) {
        let Some(q) = lookup!(self, queues, queue_id) else { return };
        unsafe {
            dawn!(
                self,
                queueWriteBuffer(q.ptr(), self.buf(dst), offset, data.as_ptr() as *const c_void, data.len())
            );
        }
    }

    pub fn queue_write_texture(
        &self,
        queue_id: id::QueueId,
        dst: &TexelCopyTextureInfo,
        data: &[u8],
        layout: &wgt::TexelCopyBufferLayout,
        size: &wgt::Extent3d,
    ) {
        let Some(q) = lookup!(self, queues, queue_id) else { return };
        let d = self.texel_copy_texture(dst);
        let l = WGPUTexelCopyBufferLayout {
            offset: layout.offset,
            bytesPerRow: layout.bytes_per_row.unwrap_or(UNDEFINED_U32),
            rowsPerImage: layout.rows_per_image.unwrap_or(UNDEFINED_U32),
        };
        let e = extent3(size);
        unsafe {
            dawn!(
                self,
                queueWriteTexture(q.ptr(), &d, data.as_ptr() as *const c_void, data.len(), &l, &e)
            );
        }
    }

    /// Submits and consumes the given command buffers.
    pub fn queue_submit(&self, queue_id: id::QueueId, command_buffers: &[id::CommandBufferId]) -> u64 {
        let Some(q) = lookup!(self, queues, queue_id) else { return 0 };
        let handles: Vec<*mut c_void> = {
            let mut objs = self.objs.lock().unwrap();
            command_buffers
                .iter()
                .filter_map(|id| objs.command_buffers.remove(&id.into_raw()))
                .map(|h| h.ptr())
                .collect()
        };
        unsafe {
            dawn!(self, queueSubmit(q.ptr(), handles.len(), handles.as_ptr()));
            for h in handles {
                dawn!(self, commandBufferRelease(h));
            }
        }
        // The C++ parent treats 0 as a failed submission. Submitting always
        // flushes, so the queue's fence will be signaled with this value.
        self.last_submitted_serial(q)
    }

    pub fn queue_on_submitted_work_done(
        &self,
        queue_id: id::QueueId,
        closure: crate::server::SubmittedWorkDoneClosure,
    ) {
        struct Ctx {
            events: std::sync::Arc<Events>,
            closure: crate::server::SubmittedWorkDoneClosure,
        }
        unsafe extern "C" fn cb(
            _status: WGPUQueueWorkDoneStatus,
            _message: WGPUStringView,
            userdata1: *mut c_void,
            _u2: *mut c_void,
        ) {
            let ctx = Box::from_raw(userdata1 as *mut Ctx);
            ctx.events.push(Event::WorkDone(ctx.closure));
        }
        let Some(q) = lookup!(self, queues, queue_id) else {
            self.events.push(Event::WorkDone(closure));
            return;
        };
        let ctx = Box::into_raw(Box::new(Ctx {
            events: self.events.clone(),
            closure,
        }));
        self.events.expect();
        unsafe {
            let info = WGPUQueueWorkDoneCallbackInfo {
                nextInChain: std::ptr::null_mut(),
                mode: WGPUCallbackMode_AllowSpontaneous,
                callback: Some(cb),
                userdata1: ctx as *mut c_void,
                userdata2: std::ptr::null_mut(),
            };
            dawn!(self, queueOnSubmittedWorkDone(q.ptr(), info));
        }
    }

    // ---- Message dispatch -----------------------------------------------

    pub unsafe fn process_message(
        &self,
        global: &Global,
        data_buffers: &[crate::ByteBuf],
        shmem_mappings: crate::FfiSlice<'_, crate::FfiSlice<'_, u8>>,
        message: Message<'static>,
    ) -> Option<Message<'static>> {
        let owner = global.owner();
        match message {
            Message::RequestAdapter { adapter_id, desc } => {
                #[allow(unused_mut)]
                let mut luid = None;
                #[cfg(windows)]
                {
                    let mut l = crate::FfiLUID { low_part: 0, high_part: 0 };
                    if crate::server::get_compositor_device_luid(&mut l) && !desc.force_fallback_adapter {
                        luid = Some((l.low_part, l.high_part as i32));
                    }
                }
                let info = self.request_adapter(adapter_id, &desc, luid).map(|adapter| {
                    let (mut raw, device, description, _vendor) = self.adapter_info(adapter);
                    let support_use_shared_texture_in_swap_chain =
                        self.supports_shared_texture_in_swap_chain(adapter, &raw);
                    let info = crate::AdapterInformation {
                        id: adapter_id,
                        limits: crate::server::restrict_limits(self.adapter_limits(adapter)),
                        features: self.adapter_features(adapter),
                        name: std::borrow::Cow::Owned(if device.is_empty() {
                            description.clone()
                        } else {
                            device
                        }),
                        vendor: raw.vendorID,
                        device: raw.deviceID,
                        device_type: device_type_from_dawn(raw.adapterType),
                        driver: std::borrow::Cow::Owned(String::new()),
                        driver_info: std::borrow::Cow::Owned(description),
                        backend: backend_from_dawn(raw.backendType),
                        support_use_shared_texture_in_swap_chain,
                        subgroup_min_size: raw.subgroupMinSize,
                        subgroup_max_size: raw.subgroupMaxSize,
                    };
                    self.free_adapter_info(&mut raw);
                    info
                });
                crate::server::send_server_message(
                    owner,
                    &ServerMessage::RequestAdapterResponse(adapter_id, info),
                );
            }
            Message::RequestDevice {
                adapter_id,
                device_id,
                queue_id,
                desc,
            } => {
                let res = self
                    .request_device(adapter_id, &desc, device_id, queue_id)
                    .map(|limits| {
                        crate::server::post_request_device(owner, device_id);
                        limits
                    })
                    .map_err(|(ty, message)| crate::RequestDeviceError { ty, message });
                crate::server::send_server_message(
                    owner,
                    &ServerMessage::RequestDeviceResponse(device_id, queue_id, res),
                );
            }
            Message::Device(id, action) => self.device_action(global, id, action, shmem_mappings),
            Message::Texture(id, action) => self.texture_action(id, action),
            Message::RenderBundleEncoder(id, cmd) => self.render_bundle_encoder_command(id, cmd),
            Message::CommandEncoder(id, cmd) => self.command_encoder_command(id, cmd),
            Message::RenderPassEncoder(id, cmd) => self.render_pass_command(id, cmd),
            Message::ComputePassEncoder(id, cmd) => self.compute_pass_command(id, cmd),
            Message::QueueWrite {
                queue_id,
                data_source,
                action,
            } => {
                let data = match data_source {
                    QueueWriteDataSource::DataBuffer(i) => data_buffers[i].as_slice(),
                    QueueWriteDataSource::Shmem(i) => shmem_mappings.as_slice()[i].as_slice(),
                };
                match action {
                    QueueWriteAction::Buffer { dst, offset } => {
                        self.queue_write_buffer(queue_id, dst, offset, data)
                    }
                    QueueWriteAction::Texture { dst, layout, size } => {
                        self.queue_write_texture(queue_id, &dst, data, &layout, &size)
                    }
                }
            }
            Message::BufferMap {
                device_id,
                buffer_id,
                mode,
                offset,
                size,
            } => {
                let host_map = match mode {
                    1 => crate::server::HostMap::Read,
                    2 => crate::server::HostMap::Write,
                    _ => {
                        if let Some(d) = self.device(device_id) {
                            self.inject_error(
                                d,
                                FfiErrorFilter::Validation,
                                "GPUBuffer.mapAsync 'mode' argument must be either GPUMapMode.READ or GPUMapMode.WRITE",
                            );
                        }
                        crate::server::send_server_message(
                            owner,
                            &ServerMessage::BufferMapResponse(
                                buffer_id,
                                BufferMapResult::Error(
                                    "GPUBuffer.mapAsync 'mode' argument must be either GPUMapMode.READ or GPUMapMode.WRITE"
                                        .into(),
                                ),
                            ),
                        );
                        return None;
                    }
                };
                let closure = crate::server::build_buffer_map_closure(
                    owner, device_id, buffer_id, host_map, offset, size,
                );
                self.buffer_map_async(buffer_id, host_map.to_wgc(), offset, size, closure, false);
            }
            Message::BufferUnmap(device_id, buffer_id, flush) => {
                crate::server::parent_buffer_unmap(owner, device_id, buffer_id, flush);
            }
            Message::QueueSubmit(queue_id, cbs, textures, sources) => {
                crate::server::parent_queue_submit(owner, queue_id, &cbs, &textures, &sources);
            }
            Message::QueueOnSubmittedWorkDone { device_id: _, queue_id } => {
                let closure = crate::server::build_submitted_work_done_closure(owner, queue_id);
                self.queue_on_submitted_work_done(queue_id, closure);
            }
            Message::DestroyBuffer(id) => {
                crate::server::dealloc_buffer_shmem(owner, id);
                self.buffer_destroy(id);
            }
            Message::DestroyTexture(id) => {
                crate::server::remove_shared_texture(owner, id);
                self.texture_destroy(id);
            }
            Message::DestroyExternalTexture(id) => self.external_texture_destroy(id),
            Message::DestroyExternalTextureSource(id) => {
                crate::server::destroy_external_texture_source(owner, id);
            }
            Message::DestroyDevice(id) => self.device_destroy(id),
            Message::DropAdapter(id) => self.adapter_remove(id),
            Message::DropDevice(id) => {
                crate::server::pre_device_drop(owner, id);
                self.device_drop(id);
            }
            Message::DropQueue(id) => {
                self.objs.lock().unwrap().queues.remove(&id.into_raw());
            }
            Message::DropBuffer(id) => {
                crate::server::dealloc_buffer_shmem(owner, id);
                self.buffer_remove(id);
            }
            Message::DropCommandEncoder(id) => self.command_encoder_remove(id),
            Message::DropRenderPassEncoder(id) => self.render_pass_remove(id),
            Message::DropComputePassEncoder(id) => self.compute_pass_remove(id),
            Message::DropRenderBundleEncoder(id) => self.render_bundle_encoder_remove(id),
            Message::DropCommandBuffer(id) => self.command_buffer_remove(id),
            Message::DropRenderBundle(id) => self.render_bundle_remove(id),
            Message::DropBindGroupLayout(id) => self.bind_group_layout_remove(id),
            Message::DropPipelineLayout(id) => self.pipeline_layout_remove(id),
            Message::DropBindGroup(id) => self.bind_group_remove(id),
            Message::DropShaderModule(id) => self.shader_module_remove(id),
            Message::DropComputePipeline(id) => self.compute_pipeline_remove(id),
            Message::DropRenderPipeline(id) => self.render_pipeline_remove(id),
            Message::DropTexture(id) => {
                crate::server::remove_shared_texture(owner, id);
                self.texture_remove(id);
            }
            Message::DropTextureView(id) => self.texture_view_remove(id),
            Message::DropExternalTexture(id) => self.external_texture_remove(id),
            Message::DropExternalTextureSource(id) => {
                crate::server::drop_external_texture_source(owner, id);
            }
            Message::DropSampler(id) => self.sampler_remove(id),
            Message::DropQuerySet(id) => self.query_set_remove(id),
            // Swap chain messages are handled by the caller, which owns the
            // swap chain configuration table.
            other @ (Message::CreateSwapChain { .. }
            | Message::SwapChainPresent { .. }
            | Message::SwapChainDrop { .. }) => return Some(other),
        }
        None
    }

    unsafe fn device_action(
        &self,
        global: &Global,
        device_id: id::DeviceId,
        action: DeviceAction<'static>,
        shmem_mappings: crate::FfiSlice<'_, crate::FfiSlice<'_, u8>>,
    ) {
        let owner = global.owner();
        match action {
            DeviceAction::CreateBuffer {
                buffer_id,
                desc,
                shmem_handle_index,
            } => {
                let has_map_flags = desc.usage.intersects(
                    wgt::BufferUsagesWebGPU::MAP_READ | wgt::BufferUsagesWebGPU::MAP_WRITE,
                );
                let needs_shmem = has_map_flags || desc.mapped_at_creation;
                let shmem_size = shmem_mappings.as_slice()[shmem_handle_index].as_slice().len();
                let shmem_allocation_failed = needs_shmem && (shmem_size as u64) < desc.size;
                if shmem_allocation_failed || desc.size > MAX_BUFFER_SIZE {
                    self.report_oom(device_id);
                    self.create_buffer(device_id, buffer_id, &desc, true);
                    return;
                }
                self.create_buffer(device_id, buffer_id, &desc, false);
                if needs_shmem {
                    let is_mapped = desc.mapped_at_creation
                        && self.buffer_mapped_range(buffer_id, 0, None).is_some();
                    crate::server::set_buffer_map_data(
                        owner,
                        device_id,
                        buffer_id,
                        has_map_flags,
                        0,
                        if is_mapped { desc.size } else { 0 },
                        is_mapped,
                        shmem_handle_index,
                    );
                }
            }
            DeviceAction::CreateTexture(id, desc, swap_chain_id) => {
                let desc = match swap_chain_id {
                    Some(sc) => global
                        .swap_chain_config(sc)
                        .expect("CreateTexture for unknown swap chain")
                        .map_label(|_| None),
                    None => desc,
                };
                let max = crate::server::MAX_TEXTURE_EXTENT;
                if desc.size.width > max
                    || desc.size.height > max
                    || desc.size.depth_or_array_layers > max
                {
                    self.create_texture(device_id, id, &desc, true);
                    self.report_oom(device_id);
                    return;
                }
                if let Some(sc) = swap_chain_id {
                    #[cfg(target_os = "windows")]
                    if crate::server::use_shared_texture_for_swap_chain(owner, sc) {
                        if self.create_swap_chain_texture(owner, sc, device_id, id, &desc) {
                            return;
                        }
                        crate::server::disable_shared_texture_for_swap_chain(owner, sc);
                    }
                    crate::server::ensure_shared_texture_for_readback(
                        owner,
                        sc,
                        device_id,
                        id,
                        desc.size.width,
                        desc.size.height,
                        desc.format,
                        desc.usage,
                    );
                }
                self.create_texture(device_id, id, &desc, false);
            }
            DeviceAction::CreateExternalTexture(id, desc) => {
                self.create_external_texture(owner, device_id, id, &desc)
            }
            DeviceAction::CreateSampler(id, desc) => self.create_sampler(device_id, id, &desc),
            DeviceAction::CreateBindGroupLayout(id, desc) => {
                self.create_bind_group_layout(device_id, id, &desc)
            }
            DeviceAction::CreateBindGroupLayoutError(id, label) => {
                let desc = wgpu_core_remote_types::binding_model::BindGroupLayoutDescriptor {
                    label,
                    entries: std::borrow::Cow::Borrowed(&[]),
                };
                self.create_bind_group_layout(device_id, id, &desc);
            }
            DeviceAction::RenderPipelineGetBindGroupLayout(pipeline, index, bgl) => {
                self.pipeline_get_bind_group_layout(false, pipeline.into_raw(), index, bgl)
            }
            DeviceAction::ComputePipelineGetBindGroupLayout(pipeline, index, bgl) => {
                self.pipeline_get_bind_group_layout(true, pipeline.into_raw(), index, bgl)
            }
            DeviceAction::CreatePipelineLayout(id, desc) => {
                self.create_pipeline_layout(device_id, id, &desc)
            }
            DeviceAction::CreateBindGroup(id, desc) => self.create_bind_group(device_id, id, &desc),
            DeviceAction::CreateShaderModule(id, label, code) => {
                let messages = self.create_shader_module(device_id, id, &label, &code);
                crate::server::send_server_message(
                    owner,
                    &ServerMessage::CreateShaderModuleResponse(id, messages),
                );
            }
            DeviceAction::CreateComputePipeline(id, desc, is_async) => {
                self.create_compute_pipeline(device_id, id, &desc, is_async)
            }
            DeviceAction::CreateRenderPipeline(id, desc, is_async) => {
                self.create_render_pipeline(device_id, id, &desc, is_async)
            }
            DeviceAction::CreateRenderBundleEncoder(id, desc) => {
                self.create_render_bundle_encoder(device_id, id, &desc)
            }
            DeviceAction::CreateQuerySet(id, desc) => self.create_query_set(device_id, id, &desc),
            DeviceAction::CreateCommandEncoder(id, desc) => {
                self.create_command_encoder(device_id, id, &desc.label)
            }
            DeviceAction::Error(error) => {
                if let Some(d) = self.device(device_id) {
                    let filter = match error.r#type {
                        wgt::error::ErrorType::OutOfMemory => FfiErrorFilter::OutOfMemory,
                        wgt::error::ErrorType::Internal => FfiErrorFilter::Internal,
                        _ => FfiErrorFilter::Validation,
                    };
                    self.inject_error(d, filter, &error.message);
                }
            }
            DeviceAction::PushErrorScope(filter) => {
                if let Some(d) = self.device(device_id) {
                    self.push_error_scope(d, error_filter_to_dawn(filter));
                }
            }
            DeviceAction::PopErrorScope => {
                if let Some(d) = self.device(device_id) {
                    self.pop_error_scope_async(device_id, d);
                } else {
                    crate::server::send_server_message(
                        owner,
                        &ServerMessage::PopErrorScopeResponse(
                            device_id,
                            FfiPopErrorScopeResultType::EmptyErrorScopeStack,
                            "popErrorScope on empty stack".into(),
                        ),
                    );
                }
            }
        }
    }

    pub fn report_oom(&self, device_id: id::DeviceId) {
        if let Some(d) = self.device(device_id) {
            self.inject_error(d, FfiErrorFilter::OutOfMemory, "Out of memory");
        }
    }

    pub fn texture_action(&self, id: id::TextureId, action: TextureAction<'_>) {
        match action {
            TextureAction::CreateView(view_id, desc) => self.texture_create_view(id, view_id, &desc),
        }
    }
}

enum RenderTarget {
    Pass(*mut c_void),
    Bundle(*mut c_void),
}

fn extent3(e: &wgt::Extent3d) -> WGPUExtent3D {
    WGPUExtent3D {
        width: e.width,
        height: e.height,
        depthOrArrayLayers: e.depth_or_array_layers,
    }
}

impl DawnServer {
    /// Creates a buffer on behalf of the C++ parent, reporting whether it fit in memory.
    pub fn create_buffer_checked(
        &self,
        device_id: id::DeviceId,
        buffer_id: id::BufferId,
        desc: &wgpu_core_remote_types::BufferDescriptor<'_>,
    ) -> bool {
        let Some(d) = self.device(device_id) else { return false };
        self.push_error_scope(d, WGPUErrorFilter_Validation);
        self.push_error_scope(d, WGPUErrorFilter_OutOfMemory);
        self.create_buffer(device_id, buffer_id, desc, false);
        let oom = self.pop_error_scope_blocking(d);
        let validation = self.pop_error_scope_blocking(d);
        if let Some((_, message)) = validation {
            log::error!("Dawn: buffer creation validation error: {message}");
            self.buffer_remove(buffer_id);
            return false;
        }
        if oom.is_some() {
            self.buffer_remove(buffer_id);
        }
        oom.is_none()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn submit_copy_texture_to_buffer(
        &self,
        device_id: id::DeviceId,
        queue_id: id::QueueId,
        command_encoder_id: id::CommandEncoderId,
        command_buffer_id: id::CommandBufferId,
        src_texture_id: id::TextureId,
        width: u32,
        height: u32,
        dst_buffer_id: id::BufferId,
        bytes_per_row: u32,
    ) -> bool {
        let Some(d) = self.device(device_id) else { return false };
        self.push_error_scope(d, WGPUErrorFilter_Validation);
        self.create_command_encoder(device_id, command_encoder_id, &None);
        self.command_encoder_command(
            command_encoder_id,
            CommandEncoderCommand::CopyTextureToBuffer {
                source: wgt::TexelCopyTextureInfo {
                    texture: src_texture_id,
                    mip_level: 0,
                    origin: wgt::Origin3d::ZERO,
                    aspect: wgt::TextureAspect::All,
                },
                destination: wgt::TexelCopyBufferInfo {
                    buffer: dst_buffer_id,
                    layout: wgt::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(bytes_per_row),
                        rows_per_image: None,
                    },
                },
                copy_size: wgt::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
            },
        );
        self.command_encoder_command(
            command_encoder_id,
            CommandEncoderCommand::Finish {
                desc: wgt::CommandBufferDescriptor { label: None },
                command_buffer_id,
            },
        );
        self.queue_submit(queue_id, &[command_buffer_id]);
        self.command_encoder_remove(command_encoder_id);
        match self.pop_error_scope_blocking(d) {
            Some((_, message)) => {
                log::error!("Dawn: submit_copy_texture_to_buffer failed: {message}");
                false
            }
            None => true,
        }
    }
}

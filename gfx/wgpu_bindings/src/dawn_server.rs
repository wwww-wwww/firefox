/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! A Dawn-backed implementation of the WebGPU server half.
//!
//! This replaces the wgpu-core `Global` used by `server.rs`. Dawn is driven
//! through its C proc table (see `dawn_sys.rs`). WebGPU object ids allocated by
//! the content process are mapped to Dawn object handles in [`Objects`].

use std::borrow::Cow;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Arc, Mutex};

use wgpu_core_remote_types::id;

use crate::dawn_convert as cv;
use crate::dawn_sys::*;
use crate::{FfiErrorFilter, FfiPopErrorScopeResultType};

pub const WHOLE_SIZE: u64 = u64::MAX;
pub const UNDEFINED_U32: u32 = u32::MAX;

extern "C" {
    fn dawn_ffi_get_procs() -> *const DawnProcTable;
    #[cfg(target_os = "windows")]
    fn dawn_ffi_device_create_queue_fence_handle(device: WGPUDevice) -> *mut c_void;
    fn dawn_ffi_queue_get_last_submitted_serial(queue: WGPUQueue) -> u64;
}

pub fn sv(s: &str) -> WGPUStringView {
    WGPUStringView {
        data: s.as_ptr() as *const _,
        length: s.len(),
    }
}

pub fn opt_sv(s: &Option<Cow<'_, str>>) -> WGPUStringView {
    match s {
        Some(s) => sv(s),
        None => WGPUStringView {
            data: std::ptr::null(),
            length: usize::MAX,
        },
    }
}

pub fn sv_to_string(v: &WGPUStringView) -> String {
    if v.data.is_null() || v.length == 0 {
        return String::new();
    }
    let len = if v.length == usize::MAX {
        unsafe { std::ffi::CStr::from_ptr(v.data) }.to_bytes().len()
    } else {
        v.length
    };
    let bytes = unsafe { std::slice::from_raw_parts(v.data as *const u8, len) };
    String::from_utf8_lossy(bytes).into_owned()
}

pub fn zeroed<T>() -> T {
    unsafe { std::mem::zeroed() }
}

macro_rules! dawn {
    ($s:expr, $f:ident($($a:expr),* $(,)?)) => {
        ($s.procs.$f.expect(concat!("missing Dawn proc ", stringify!($f))))($($a),*)
    };
}
pub(crate) use dawn;

/// A raw Dawn object handle. Handles are only touched on the WebGPU parent
/// thread, so sharing them across the (Mutex protected) tables is fine.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct H(pub usize);

impl H {
    pub fn ptr(self) -> *mut c_void {
        self.0 as *mut c_void
    }
    pub fn from_ptr(p: *mut c_void) -> Option<H> {
        if p.is_null() {
            None
        } else {
            Some(H(p as usize))
        }
    }
}

unsafe impl Send for H {}
unsafe impl Sync for H {}

type Table<T> = HashMap<id::RawId, T>;

pub struct DeviceInfo {
    pub handle: H,
    pub queue: H,
    ctx: usize,
}

#[derive(Default)]
pub struct Objects {
    pub adapters: Table<H>,
    pub devices: Table<DeviceInfo>,
    pub queues: Table<H>,
    pub buffers: Table<H>,
    pub textures: Table<H>,
    pub texture_views: Table<H>,
    pub samplers: Table<H>,
    pub bind_group_layouts: Table<H>,
    pub pipeline_layouts: Table<H>,
    pub bind_groups: Table<H>,
    pub shader_modules: Table<H>,
    pub compute_pipelines: Table<H>,
    pub render_pipelines: Table<H>,
    pub command_encoders: Table<H>,
    pub command_buffers: Table<H>,
    pub render_pass_encoders: Table<H>,
    pub compute_pass_encoders: Table<H>,
    pub render_bundle_encoders: Table<H>,
    pub render_bundles: Table<H>,
    pub query_sets: Table<H>,
    pub external_textures: Table<H>,
    /// Shared texture memory backing imported textures, keyed by texture id.
    pub shared_memories: Table<H>,
}

pub struct SendPtr<T>(pub *mut T);
unsafe impl<T> Send for SendPtr<T> {}

/// Something that happened inside Dawn that must be reported to content or to
/// the C++ parent. Dawn callbacks only enqueue events; [`DawnServer::flush_events`]
/// delivers them on the WebGPU parent thread.
pub enum Event {
    Uncaptured(id::DeviceId, FfiErrorFilter, String),
    DeviceLost(id::DeviceId, crate::FfiDeviceLostReason, String),
    PopErrorScope(id::DeviceId, FfiPopErrorScopeResultType, String),
    BufferMap(crate::server::BufferMapClosure, WGPUMapAsyncStatus),
    WorkDone(crate::server::SubmittedWorkDoneClosure),
    Pipeline(PipelineEvent),
}

pub enum PipelineEvent {
    Compute(id::ComputePipelineId, Option<(bool, String)>),
    Render(id::RenderPipelineId, Option<(bool, String)>),
}

unsafe impl Send for Event {}

#[derive(Default)]
pub struct Events {
    queue: Mutex<Vec<Event>>,
    /// Asynchronous operations that have been started but whose completion
    /// event has not been delivered yet. Used to poll quickly only when needed.
    waiting: std::sync::atomic::AtomicUsize,
}

impl Events {
    pub fn expect(&self) {
        self.waiting.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    fn completed(&self) {
        let _ = self.waiting.fetch_update(
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
            |v| Some(v.saturating_sub(1)),
        );
    }
    pub fn has_waiting(&self) -> bool {
        self.waiting.load(std::sync::atomic::Ordering::SeqCst) > 0
    }
    pub fn push(&self, e: Event) {
        self.queue.lock().unwrap().push(e);
    }
    fn take(&self) -> Vec<Event> {
        std::mem::take(&mut *self.queue.lock().unwrap())
    }
}

struct DeviceCtx {
    events: Arc<Events>,
    device_id: id::DeviceId,
}

pub struct DawnServer {
    pub procs: &'static DawnProcTable,
    pub instance: WGPUInstance,
    pub objs: Mutex<Objects>,
    pub events: Arc<Events>,
}

unsafe impl Send for DawnServer {}
unsafe impl Sync for DawnServer {}

impl Drop for DawnServer {
    fn drop(&mut self) {
        unsafe {
            let objs = self.objs.get_mut().unwrap();
            for (_, d) in objs.devices.drain() {
                dawn!(self, queueRelease(d.queue.ptr()));
                dawn!(self, deviceRelease(d.handle.ptr()));
                drop(Box::from_raw(d.ctx as *mut DeviceCtx));
            }
            for (_, a) in objs.adapters.drain() {
                dawn!(self, adapterRelease(a.ptr()));
            }
            dawn!(self, instanceRelease(self.instance));
        }
    }
}

macro_rules! lookup {
    ($self:expr, $table:ident, $id:expr) => {
        $self.objs.lock().unwrap().$table.get(&$id.into_raw()).copied()
    };
}
pub(crate) use lookup;

impl DawnServer {
    pub fn new() -> Option<DawnServer> {
        unsafe {
            let procs = &*dawn_ffi_get_procs();
            let features = [WGPUInstanceFeatureName_TimedWaitAny];
            let mut desc: WGPUInstanceDescriptor = zeroed();
            desc.requiredFeatureCount = features.len();
            desc.requiredFeatures = features.as_ptr();
            let instance = (procs.createInstance?)(&desc);
            if instance.is_null() {
                log::error!("Dawn: failed to create instance");
                return None;
            }
            Some(DawnServer {
                procs,
                instance,
                objs: Mutex::new(Objects::default()),
                events: Arc::new(Events::default()),
            })
        }
    }

    pub fn device(&self, id: id::DeviceId) -> Option<H> {
        self.objs
            .lock()
            .unwrap()
            .devices
            .get(&id.into_raw())
            .map(|d| d.handle)
    }

    pub fn queue_of_device(&self, id: id::DeviceId) -> Option<H> {
        self.objs
            .lock()
            .unwrap()
            .devices
            .get(&id.into_raw())
            .map(|d| d.queue)
    }

    /// Whether canvases can be presented by sharing their texture and the queue's
    /// fence with the compositor, rather than by reading them back.
    pub fn supports_shared_texture_in_swap_chain(
        &self,
        adapter: H,
        info: &WGPUAdapterInfo,
    ) -> bool {
        cfg!(target_os = "windows")
            && info.backendType == WGPUBackendType_D3D12
            && info.adapterType != WGPUAdapterType_CPU
            && [
                WGPUFeatureName_SharedTextureMemoryDXGISharedHandle,
                WGPUFeatureName_SharedFenceDXGISharedHandle,
            ]
            .into_iter()
            .all(|f| unsafe { dawn!(self, adapterHasFeature(adapter.ptr(), f)) } != 0)
    }

    /// Returns a shared handle, owned by the caller, to the fence signaled with
    /// the values returned by [`Self::queue_submit`].
    #[cfg(target_os = "windows")]
    pub fn create_queue_fence_handle(&self, device_id: id::DeviceId) -> *mut c_void {
        match self.device(device_id) {
            Some(d) => unsafe { dawn_ffi_device_create_queue_fence_handle(d.ptr()) },
            None => std::ptr::null_mut(),
        }
    }

    pub fn last_submitted_serial(&self, queue: H) -> u64 {
        unsafe { dawn_ffi_queue_get_last_submitted_serial(queue.ptr()) }
    }

    /// Waits for `future` to complete. Callbacks registered with
    /// `WGPUCallbackMode_WaitAnyOnly` run from inside this call.
    pub fn wait_future(&self, future: WGPUFuture) -> bool {
        unsafe {
            let mut info = WGPUFutureWaitInfo {
                future,
                completed: 0,
            };
            let status = dawn!(self, instanceWaitAny(self.instance, 1, &mut info, 10_000_000_000));
            status == WGPUWaitStatus_Success
        }
    }

    pub fn flush_events(&self, parent: crate::server::WebGPUParentPtr) {
        for event in self.events.take() {
            if matches!(
                event,
                Event::PopErrorScope(..) | Event::BufferMap(..) | Event::WorkDone(..) | Event::Pipeline(..)
            ) {
                self.events.completed();
            }
            match event {
                Event::Uncaptured(device_id, ty, message) => {
                    crate::server::send_server_message(
                        parent,
                        &crate::ServerMessage::UncapturedError(device_id, ty, message.into()),
                    );
                }
                Event::DeviceLost(device_id, reason, message) => {
                    crate::server::send_server_message(
                        parent,
                        &crate::ServerMessage::DeviceLost(device_id, reason, message.into()),
                    );
                }
                Event::PopErrorScope(device_id, ty, message) => {
                    crate::server::send_server_message(
                        parent,
                        &crate::ServerMessage::PopErrorScopeResponse(device_id, ty, message.into()),
                    );
                }
                Event::BufferMap(closure, status) => unsafe {
                    (closure.callback)(closure.user_data, buffer_map_status(status));
                },
                Event::WorkDone(closure) => unsafe {
                    (closure.callback)(closure.user_data);
                },
                Event::Pipeline(p) => {
                    let msg = match p {
                        PipelineEvent::Compute(pipeline_id, error) => {
                            crate::ServerMessage::CreateComputePipelineResponse {
                                pipeline_id,
                                error: error.map(|(is_validation_error, error)| {
                                    crate::PipelineError {
                                        is_validation_error,
                                        error,
                                    }
                                }),
                            }
                        }
                        PipelineEvent::Render(pipeline_id, error) => {
                            crate::ServerMessage::CreateRenderPipelineResponse {
                                pipeline_id,
                                error: error.map(|(is_validation_error, error)| {
                                    crate::PipelineError {
                                        is_validation_error,
                                        error,
                                    }
                                }),
                            }
                        }
                    };
                    crate::server::send_server_message(parent, &msg);
                }
            }
        }
    }

    /// Ticks every device and processes completed async operations.
    pub fn poll_all(&self, parent: crate::server::WebGPUParentPtr, wait: bool) {
        let devices: Vec<H> = self
            .objs
            .lock()
            .unwrap()
            .devices
            .values()
            .map(|d| d.handle)
            .collect();
        unsafe {
            for d in &devices {
                dawn!(self, deviceTick(d.ptr()));
            }
            dawn!(self, instanceProcessEvents(self.instance));
        }
        if wait {
            for d in &devices {
                self.wait_idle(*d);
            }
        }
        self.flush_events(parent);
    }

    pub fn wait_idle(&self, device: H) {
        let queue = {
            let objs = self.objs.lock().unwrap();
            objs.devices
                .values()
                .find(|d| d.handle == device)
                .map(|d| d.queue)
        };
        let Some(queue) = queue else { return };
        unsafe {
            let info = WGPUQueueWorkDoneCallbackInfo {
                nextInChain: std::ptr::null_mut(),
                mode: WGPUCallbackMode_WaitAnyOnly,
                callback: Some(noop_work_done),
                userdata1: std::ptr::null_mut(),
                userdata2: std::ptr::null_mut(),
            };
            let future = dawn!(self, queueOnSubmittedWorkDone(queue.ptr(), info));
            self.wait_future(future);
            dawn!(self, deviceTick(device.ptr()));
        }
    }

    // ---- Adapters and devices ------------------------------------------

    pub fn request_adapter(
        &self,
        adapter_id: id::AdapterId,
        desc: &wgpu_core_remote_types::RequestAdapterOptions,
        compositor_luid: Option<(u32, i32)>,
    ) -> Option<H> {
        #[repr(C)]
        struct LuidOptions {
            chain: WGPUChainedStruct,
            low: u32,
            high: i32,
        }
        let mut luid = LuidOptions {
            chain: WGPUChainedStruct {
                next: std::ptr::null_mut(),
                sType: WGPUSType_RequestAdapterOptionsLUID,
            },
            low: 0,
            high: 0,
        };
        let mut options: WGPURequestAdapterOptions = zeroed();
        options.featureLevel = WGPUFeatureLevel_Core;
        options.powerPreference = match desc.power_preference {
            wgt::PowerPreference::None => WGPUPowerPreference_Undefined,
            wgt::PowerPreference::LowPower => WGPUPowerPreference_LowPower,
            wgt::PowerPreference::HighPerformance => WGPUPowerPreference_HighPerformance,
        };
        options.forceFallbackAdapter = desc.force_fallback_adapter as u32;
        #[cfg(windows)]
        {
            options.backendType = WGPUBackendType_D3D12;
            if let Some((low, high)) = compositor_luid {
                luid.low = low;
                luid.high = high;
                options.nextInChain = &mut luid.chain;
            }
        }
        #[cfg(not(windows))]
        let _ = (&mut luid, compositor_luid);

        struct Out {
            adapter: WGPUAdapter,
        }
        unsafe extern "C" fn on_adapter(
            status: WGPURequestAdapterStatus,
            adapter: WGPUAdapter,
            _message: WGPUStringView,
            userdata1: *mut c_void,
            _userdata2: *mut c_void,
        ) {
            let out = &mut *(userdata1 as *mut Out);
            if status == WGPURequestAdapterStatus_Success {
                out.adapter = adapter;
            }
        }
        let mut out = Out {
            adapter: std::ptr::null_mut(),
        };
        unsafe {
            let info = WGPURequestAdapterCallbackInfo {
                nextInChain: std::ptr::null_mut(),
                mode: WGPUCallbackMode_WaitAnyOnly,
                callback: Some(on_adapter),
                userdata1: &mut out as *mut Out as *mut c_void,
                userdata2: std::ptr::null_mut(),
            };
            let future = dawn!(self, instanceRequestAdapter(self.instance, &options, info));
            self.wait_future(future);
        }
        let handle = H::from_ptr(out.adapter)?;
        self.objs
            .lock()
            .unwrap()
            .adapters
            .insert(adapter_id.into_raw(), handle);
        Some(handle)
    }

    pub fn adapter_limits(&self, adapter: H) -> wgt::Limits {
        let mut limits: WGPULimits = zeroed();
        unsafe {
            dawn!(self, adapterGetLimits(adapter.ptr(), &mut limits));
        }
        limits_from_dawn(&limits)
    }

    pub fn device_limits(&self, device: H) -> wgt::Limits {
        let mut limits: WGPULimits = zeroed();
        unsafe {
            dawn!(self, deviceGetLimits(device.ptr(), &mut limits));
        }
        limits_from_dawn(&limits)
    }

    pub fn adapter_features(&self, adapter: H) -> wgt::FeaturesWebGPU {
        let mut features: WGPUSupportedFeatures = zeroed();
        unsafe {
            dawn!(self, adapterGetFeatures(adapter.ptr(), &mut features));
        }
        features_from_dawn(&features)
    }

    pub fn adapter_info(&self, adapter: H) -> (WGPUAdapterInfo, String, String, String) {
        let mut info: WGPUAdapterInfo = zeroed();
        unsafe {
            dawn!(self, adapterGetInfo(adapter.ptr(), &mut info));
        }
        let device = sv_to_string(&info.device);
        let description = sv_to_string(&info.description);
        let vendor = sv_to_string(&info.vendor);
        (info, device, description, vendor)
    }

    pub fn free_adapter_info(&self, info: &mut WGPUAdapterInfo) {
        unsafe {
            dawn!(self, adapterInfoFreeMembers(*info));
        }
    }

    pub fn request_device(
        &self,
        adapter_id: id::AdapterId,
        desc: &wgpu_core_remote_types::DeviceDescriptor<'_>,
        device_id: id::DeviceId,
        queue_id: id::QueueId,
    ) -> Result<wgt::Limits, (crate::FfiRequestDeviceErrorType, String)> {
        let adapter = lookup!(self, adapters, adapter_id).ok_or((
            crate::FfiRequestDeviceErrorType::OperationError,
            "unknown adapter".to_string(),
        ))?;

        let mut required = features_to_dawn(desc.required_features);
        // Features needed to import decoded video frames from shared handles.
        for f in [
            WGPUFeatureName_DawnMultiPlanarFormats,
            WGPUFeatureName_MultiPlanarFormatP010,
            WGPUFeatureName_Unorm16TextureFormats,
            WGPUFeatureName_SharedTextureMemoryDXGISharedHandle,
            WGPUFeatureName_SharedFenceDXGISharedHandle,
        ] {
            if unsafe { dawn!(self, adapterHasFeature(adapter.ptr(), f)) } != 0 {
                required.push(f);
            }
        }
        let supported = self.adapter_features(adapter);
        for (flag, _) in FEATURE_TABLE {
            if desc.required_features.contains(*flag) && !supported.contains(*flag) {
                return Err((
                    crate::FfiRequestDeviceErrorType::TypeError,
                    "Unsupported feature requested".to_string(),
                ));
            }
        }
        let limits = limits_to_dawn(&desc.required_limits);

        let ctx = Box::into_raw(Box::new(DeviceCtx {
            events: self.events.clone(),
            device_id,
        }));

        let toggle = std::ffi::CString::new("disallow_unsafe_apis").unwrap();
        let enabled = [toggle.as_ptr()];
        let mut toggles: WGPUDawnTogglesDescriptor = zeroed();
        toggles.chain.sType = WGPUSType_DawnTogglesDescriptor;
        toggles.enabledToggleCount = 1;
        toggles.enabledToggles = enabled.as_ptr();

        let mut dd: WGPUDeviceDescriptor = zeroed();
        dd.nextInChain = &mut toggles.chain;
        dd.label = opt_sv(&desc.label);
        dd.requiredFeatureCount = required.len();
        dd.requiredFeatures = required.as_ptr();
        dd.requiredLimits = &limits;
        dd.deviceLostCallbackInfo = WGPUDeviceLostCallbackInfo {
            nextInChain: std::ptr::null_mut(),
            mode: WGPUCallbackMode_AllowSpontaneous,
            callback: Some(on_device_lost),
            userdata1: ctx as *mut c_void,
            userdata2: std::ptr::null_mut(),
        };
        dd.uncapturedErrorCallbackInfo = WGPUUncapturedErrorCallbackInfo {
            nextInChain: std::ptr::null_mut(),
            callback: Some(on_uncaptured_error),
            userdata1: ctx as *mut c_void,
            userdata2: std::ptr::null_mut(),
        };

        let device = unsafe { dawn!(self, adapterCreateDevice(adapter.ptr(), &dd)) };
        let Some(device) = H::from_ptr(device) else {
            unsafe { drop(Box::from_raw(ctx)) };
            return Err((
                crate::FfiRequestDeviceErrorType::OperationError,
                "Failed to create device".to_string(),
            ));
        };
        unsafe {
            dawn!(
                self,
                deviceSetLoggingCallback(
                    device.ptr(),
                    WGPULoggingCallbackInfo {
                        nextInChain: std::ptr::null_mut(),
                        callback: Some(on_dawn_log),
                        userdata1: std::ptr::null_mut(),
                        userdata2: std::ptr::null_mut(),
                    }
                )
            )
        };
        let queue = unsafe { dawn!(self, deviceGetQueue(device.ptr())) };
        let queue = H::from_ptr(queue).unwrap();

        let limits = self.device_limits(device);
        let mut objs = self.objs.lock().unwrap();
        objs.devices.insert(
            device_id.into_raw(),
            DeviceInfo {
                handle: device,
                queue,
                ctx: ctx as usize,
            },
        );
        objs.queues.insert(queue_id.into_raw(), queue);
        Ok(limits)
    }

    pub fn push_error_scope(&self, device: H, filter: u32) {
        unsafe {
            dawn!(self, devicePushErrorScope(device.ptr(), filter));
        }
    }

    /// Pops an error scope and waits for the result.
    pub fn pop_error_scope_blocking(&self, device: H) -> Option<(u32, String)> {
        struct Out {
            ty: u32,
            msg: String,
        }
        unsafe extern "C" fn cb(
            status: WGPUPopErrorScopeStatus,
            ty: WGPUErrorType,
            message: WGPUStringView,
            userdata1: *mut c_void,
            _u2: *mut c_void,
        ) {
            let out = &mut *(userdata1 as *mut Out);
            if status == WGPUPopErrorScopeStatus_Success {
                out.ty = ty;
                out.msg = sv_to_string(&message);
            } else {
                out.ty = WGPUErrorType_Unknown;
            }
        }
        let mut out = Out {
            ty: WGPUErrorType_NoError,
            msg: String::new(),
        };
        unsafe {
            let info = WGPUPopErrorScopeCallbackInfo {
                nextInChain: std::ptr::null_mut(),
                mode: WGPUCallbackMode_WaitAnyOnly,
                callback: Some(cb),
                userdata1: &mut out as *mut Out as *mut c_void,
                userdata2: std::ptr::null_mut(),
            };
            let future = dawn!(self, devicePopErrorScope(device.ptr(), info));
            self.wait_future(future);
        }
        if out.ty == WGPUErrorType_NoError {
            None
        } else {
            Some((out.ty, out.msg))
        }
    }

    /// Pops an error scope without blocking; the result is delivered to content
    /// as a `PopErrorScopeResponse` during the next event flush.
    pub fn pop_error_scope_async(&self, device_id: id::DeviceId, device: H) {
        struct Ctx {
            events: Arc<Events>,
            device_id: id::DeviceId,
        }
        unsafe extern "C" fn cb(
            status: WGPUPopErrorScopeStatus,
            ty: WGPUErrorType,
            message: WGPUStringView,
            userdata1: *mut c_void,
            _u2: *mut c_void,
        ) {
            let ctx = Box::from_raw(userdata1 as *mut Ctx);
            let (ty, msg) = if status != WGPUPopErrorScopeStatus_Success {
                (
                    FfiPopErrorScopeResultType::EmptyErrorScopeStack,
                    "popErrorScope on empty stack".to_string(),
                )
            } else {
                let ty = match ty {
                    WGPUErrorType_NoError => FfiPopErrorScopeResultType::NoError,
                    WGPUErrorType_Validation => FfiPopErrorScopeResultType::Validation,
                    WGPUErrorType_OutOfMemory => FfiPopErrorScopeResultType::OutOfMemory,
                    _ => FfiPopErrorScopeResultType::Internal,
                };
                (ty, sv_to_string(&message))
            };
            ctx.events.push(Event::PopErrorScope(ctx.device_id, ty, msg));
        }
        let ctx = Box::into_raw(Box::new(Ctx {
            events: self.events.clone(),
            device_id,
        }));
        self.events.expect();
        unsafe {
            let info = WGPUPopErrorScopeCallbackInfo {
                nextInChain: std::ptr::null_mut(),
                mode: WGPUCallbackMode_AllowSpontaneous,
                callback: Some(cb),
                userdata1: ctx as *mut c_void,
                userdata2: std::ptr::null_mut(),
            };
            dawn!(self, devicePopErrorScope(device.ptr(), info));
        }
    }

    pub fn inject_error(&self, device: H, filter: FfiErrorFilter, message: &str) {
        let ty = match filter {
            FfiErrorFilter::Validation => WGPUErrorType_Validation,
            FfiErrorFilter::OutOfMemory => WGPUErrorType_OutOfMemory,
            FfiErrorFilter::Internal => WGPUErrorType_Validation,
        };
        unsafe {
            dawn!(self, deviceInjectError(device.ptr(), ty, sv(message)));
        }
    }

    pub fn device_destroy(&self, id: id::DeviceId) {
        if let Some(d) = self.device(id) {
            unsafe {
                dawn!(self, deviceDestroy(d.ptr()));
            }
        }
    }

    pub fn device_drop(&self, id: id::DeviceId) {
        let info = self.objs.lock().unwrap().devices.remove(&id.into_raw());
        if let Some(info) = info {
            unsafe {
                dawn!(self, deviceDestroy(info.handle.ptr()));
                dawn!(self, queueRelease(info.queue.ptr()));
                dawn!(self, deviceRelease(info.handle.ptr()));
                // The ctx stays alive: Dawn may still deliver a device-lost
                // callback after the final release.
            }
        }
    }
}

unsafe extern "C" fn noop_work_done(
    _status: WGPUQueueWorkDoneStatus,
    _message: WGPUStringView,
    _u1: *mut c_void,
    _u2: *mut c_void,
) {
}

unsafe extern "C" fn on_device_lost(
    _device: *const WGPUDevice,
    reason: WGPUDeviceLostReason,
    message: WGPUStringView,
    userdata1: *mut c_void,
    _u2: *mut c_void,
) {
    if reason == WGPUDeviceLostReason_CallbackCancelled
        || reason == WGPUDeviceLostReason_FailedCreation
    {
        return;
    }
    let ctx = &*(userdata1 as *const DeviceCtx);
    let reason = if reason == WGPUDeviceLostReason_Destroyed {
        crate::FfiDeviceLostReason::Destroyed
    } else {
        crate::FfiDeviceLostReason::Unknown
    };
    ctx.events
        .push(Event::DeviceLost(ctx.device_id, reason, sv_to_string(&message)));
}

unsafe extern "C" fn on_dawn_log(
    ty: WGPULoggingType,
    message: WGPUStringView,
    _u1: *mut c_void,
    _u2: *mut c_void,
) {
    let msg = sv_to_string(&message);
    match ty {
        WGPULoggingType_Error => log::error!("Dawn: {msg}"),
        WGPULoggingType_Warning => log::warn!("Dawn: {msg}"),
        _ => log::info!("Dawn: {msg}"),
    }
    eprintln!("Dawn[{ty}]: {msg}");
}

unsafe extern "C" fn on_uncaptured_error(
    _device: *const WGPUDevice,
    ty: WGPUErrorType,
    message: WGPUStringView,
    userdata1: *mut c_void,
    _u2: *mut c_void,
) {
    let ctx = &*(userdata1 as *const DeviceCtx);
    let ty = match ty {
        WGPUErrorType_OutOfMemory => FfiErrorFilter::OutOfMemory,
        WGPUErrorType_Validation => FfiErrorFilter::Validation,
        _ => FfiErrorFilter::Internal,
    };
    ctx.events
        .push(Event::Uncaptured(ctx.device_id, ty, sv_to_string(&message)));
}

pub fn buffer_map_status(status: WGPUMapAsyncStatus) -> crate::server::BufferMapAsyncStatus {
    use crate::server::BufferMapAsyncStatus as S;
    match status {
        WGPUMapAsyncStatus_Success => S::Success,
        WGPUMapAsyncStatus_Aborted | WGPUMapAsyncStatus_CallbackCancelled => S::Invalid,
        _ => S::Error,
    }
}

const FEATURE_TABLE: &[(wgt::FeaturesWebGPU, u32)] = &[
    (wgt::FeaturesWebGPU::DEPTH_CLIP_CONTROL, WGPUFeatureName_DepthClipControl),
    (wgt::FeaturesWebGPU::DEPTH32FLOAT_STENCIL8, WGPUFeatureName_Depth32FloatStencil8),
    (wgt::FeaturesWebGPU::TEXTURE_COMPRESSION_BC, WGPUFeatureName_TextureCompressionBC),
    (wgt::FeaturesWebGPU::TEXTURE_COMPRESSION_BC_SLICED_3D, WGPUFeatureName_TextureCompressionBCSliced3D),
    (wgt::FeaturesWebGPU::TEXTURE_COMPRESSION_ETC2, WGPUFeatureName_TextureCompressionETC2),
    (wgt::FeaturesWebGPU::TEXTURE_COMPRESSION_ASTC, WGPUFeatureName_TextureCompressionASTC),
    (wgt::FeaturesWebGPU::TEXTURE_COMPRESSION_ASTC_SLICED_3D, WGPUFeatureName_TextureCompressionASTCSliced3D),
    (wgt::FeaturesWebGPU::TIMESTAMP_QUERY, WGPUFeatureName_TimestampQuery),
    (wgt::FeaturesWebGPU::INDIRECT_FIRST_INSTANCE, WGPUFeatureName_IndirectFirstInstance),
    (wgt::FeaturesWebGPU::SHADER_F16, WGPUFeatureName_ShaderF16),
    (wgt::FeaturesWebGPU::RG11B10UFLOAT_RENDERABLE, WGPUFeatureName_RG11B10UfloatRenderable),
    (wgt::FeaturesWebGPU::BGRA8UNORM_STORAGE, WGPUFeatureName_BGRA8UnormStorage),
    (wgt::FeaturesWebGPU::FLOAT32_FILTERABLE, WGPUFeatureName_Float32Filterable),
    (wgt::FeaturesWebGPU::FLOAT32_BLENDABLE, WGPUFeatureName_Float32Blendable),
    (wgt::FeaturesWebGPU::DUAL_SOURCE_BLENDING, WGPUFeatureName_DualSourceBlending),
    (wgt::FeaturesWebGPU::CLIP_DISTANCES, WGPUFeatureName_ClipDistances),
    (wgt::FeaturesWebGPU::PRIMITIVE_INDEX, WGPUFeatureName_PrimitiveIndex),
    (wgt::FeaturesWebGPU::TEXTURE_COMPONENT_SWIZZLE, WGPUFeatureName_TextureComponentSwizzle),
];

fn features_from_dawn(f: &WGPUSupportedFeatures) -> wgt::FeaturesWebGPU {
    let mut out = wgt::FeaturesWebGPU::empty();
    if f.features.is_null() {
        return out;
    }
    let list = unsafe { std::slice::from_raw_parts(f.features, f.featureCount) };
    for name in list {
        for (flag, dawn_name) in FEATURE_TABLE {
            if dawn_name == name {
                out.insert(*flag);
            }
        }
    }
    out
}

fn features_to_dawn(f: wgt::FeaturesWebGPU) -> Vec<u32> {
    FEATURE_TABLE
        .iter()
        .filter(|(flag, _)| f.contains(*flag))
        .map(|(_, name)| *name)
        .collect()
}

fn limits_from_dawn(l: &WGPULimits) -> wgt::Limits {
    let mut out = wgt::Limits::default();
    out.max_texture_dimension_1d = l.maxTextureDimension1D;
    out.max_texture_dimension_2d = l.maxTextureDimension2D;
    out.max_texture_dimension_3d = l.maxTextureDimension3D;
    out.max_texture_array_layers = l.maxTextureArrayLayers;
    out.max_bind_groups = l.maxBindGroups;
    out.max_bind_groups_plus_vertex_buffers = l.maxBindGroupsPlusVertexBuffers;
    out.max_bindings_per_bind_group = l.maxBindingsPerBindGroup;
    out.max_dynamic_uniform_buffers_per_pipeline_layout = l.maxDynamicUniformBuffersPerPipelineLayout;
    out.max_dynamic_storage_buffers_per_pipeline_layout = l.maxDynamicStorageBuffersPerPipelineLayout;
    out.max_sampled_textures_per_shader_stage = l.maxSampledTexturesPerShaderStage;
    out.max_samplers_per_shader_stage = l.maxSamplersPerShaderStage;
    out.max_storage_buffers_per_shader_stage = l.maxStorageBuffersPerShaderStage;
    out.max_storage_textures_per_shader_stage = l.maxStorageTexturesPerShaderStage;
    out.max_uniform_buffers_per_shader_stage = l.maxUniformBuffersPerShaderStage;
    out.max_uniform_buffer_binding_size = l.maxUniformBufferBindingSize as _;
    out.max_storage_buffer_binding_size = l.maxStorageBufferBindingSize as _;
    out.min_uniform_buffer_offset_alignment = l.minUniformBufferOffsetAlignment;
    out.min_storage_buffer_offset_alignment = l.minStorageBufferOffsetAlignment;
    out.max_vertex_buffers = l.maxVertexBuffers;
    out.max_buffer_size = l.maxBufferSize as _;
    out.max_vertex_attributes = l.maxVertexAttributes;
    out.max_vertex_buffer_array_stride = l.maxVertexBufferArrayStride;
    out.max_inter_stage_shader_variables = l.maxInterStageShaderVariables;
    out.max_color_attachments = l.maxColorAttachments;
    out.max_color_attachment_bytes_per_sample = l.maxColorAttachmentBytesPerSample;
    out.max_compute_workgroup_storage_size = l.maxComputeWorkgroupStorageSize;
    out.max_compute_invocations_per_workgroup = l.maxComputeInvocationsPerWorkgroup;
    out.max_compute_workgroup_size_x = l.maxComputeWorkgroupSizeX;
    out.max_compute_workgroup_size_y = l.maxComputeWorkgroupSizeY;
    out.max_compute_workgroup_size_z = l.maxComputeWorkgroupSizeZ;
    out.max_compute_workgroups_per_dimension = l.maxComputeWorkgroupsPerDimension;
    out.max_immediate_size = l.maxImmediateSize;
    out
}

fn limits_to_dawn(l: &wgt::Limits) -> WGPULimits {
    let mut out: WGPULimits = zeroed();
    out.maxTextureDimension1D = l.max_texture_dimension_1d;
    out.maxTextureDimension2D = l.max_texture_dimension_2d;
    out.maxTextureDimension3D = l.max_texture_dimension_3d;
    out.maxTextureArrayLayers = l.max_texture_array_layers;
    out.maxBindGroups = l.max_bind_groups;
    out.maxBindGroupsPlusVertexBuffers = l.max_bind_groups_plus_vertex_buffers;
    out.maxBindingsPerBindGroup = l.max_bindings_per_bind_group;
    out.maxDynamicUniformBuffersPerPipelineLayout = l.max_dynamic_uniform_buffers_per_pipeline_layout;
    out.maxDynamicStorageBuffersPerPipelineLayout = l.max_dynamic_storage_buffers_per_pipeline_layout;
    out.maxSampledTexturesPerShaderStage = l.max_sampled_textures_per_shader_stage;
    out.maxSamplersPerShaderStage = l.max_samplers_per_shader_stage;
    out.maxStorageBuffersPerShaderStage = l.max_storage_buffers_per_shader_stage;
    out.maxStorageTexturesPerShaderStage = l.max_storage_textures_per_shader_stage;
    out.maxUniformBuffersPerShaderStage = l.max_uniform_buffers_per_shader_stage;
    out.maxUniformBufferBindingSize = l.max_uniform_buffer_binding_size as u64;
    out.maxStorageBufferBindingSize = l.max_storage_buffer_binding_size as u64;
    out.minUniformBufferOffsetAlignment = l.min_uniform_buffer_offset_alignment;
    out.minStorageBufferOffsetAlignment = l.min_storage_buffer_offset_alignment;
    out.maxVertexBuffers = l.max_vertex_buffers;
    out.maxBufferSize = l.max_buffer_size as u64;
    out.maxVertexAttributes = l.max_vertex_attributes;
    out.maxVertexBufferArrayStride = l.max_vertex_buffer_array_stride;
    out.maxInterStageShaderVariables = l.max_inter_stage_shader_variables;
    out.maxColorAttachments = l.max_color_attachments;
    out.maxColorAttachmentBytesPerSample = l.max_color_attachment_bytes_per_sample;
    out.maxComputeWorkgroupStorageSize = l.max_compute_workgroup_storage_size;
    out.maxComputeInvocationsPerWorkgroup = l.max_compute_invocations_per_workgroup;
    out.maxComputeWorkgroupSizeX = l.max_compute_workgroup_size_x;
    out.maxComputeWorkgroupSizeY = l.max_compute_workgroup_size_y;
    out.maxComputeWorkgroupSizeZ = l.max_compute_workgroup_size_z;
    out.maxComputeWorkgroupsPerDimension = l.max_compute_workgroups_per_dimension;
    out.maxImmediateSize = l.max_immediate_size;
    out
}

pub fn backend_from_dawn(b: WGPUBackendType) -> wgt::Backend {
    match b {
        WGPUBackendType_D3D12 => wgt::Backend::Dx12,
        WGPUBackendType_Metal => wgt::Backend::Metal,
        WGPUBackendType_Vulkan => wgt::Backend::Vulkan,
        WGPUBackendType_OpenGL | WGPUBackendType_OpenGLES => wgt::Backend::Gl,
        _ => wgt::Backend::Noop,
    }
}

pub fn device_type_from_dawn(t: WGPUAdapterType) -> wgt::DeviceType {
    match t {
        WGPUAdapterType_DiscreteGPU => wgt::DeviceType::DiscreteGpu,
        WGPUAdapterType_IntegratedGPU => wgt::DeviceType::IntegratedGpu,
        WGPUAdapterType_CPU => wgt::DeviceType::Cpu,
        _ => wgt::DeviceType::Other,
    }
}

pub fn error_filter_to_dawn(f: FfiErrorFilter) -> u32 {
    match f {
        FfiErrorFilter::Validation => WGPUErrorFilter_Validation,
        FfiErrorFilter::OutOfMemory => WGPUErrorFilter_OutOfMemory,
        FfiErrorFilter::Internal => WGPUErrorFilter_Internal,
    }
}

pub use cv::*;

static MAPPING_TOKENS: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// Allocates an opaque token standing in for a wgpu-core `BufferMapping`. The
/// C++ side only stores and returns it; the mapped memory is owned by Dawn.
pub fn new_mapping_token<T>() -> *mut T {
    let token = Box::into_raw(Box::new(0u8)) as usize;
    MAPPING_TOKENS.lock().unwrap().push(token);
    token as *mut T
}

/// Returns whether `token` was created by [`new_mapping_token`], freeing it if so.
pub fn free_mapping_token<T>(token: *mut T) -> bool {
    let mut tokens = MAPPING_TOKENS.lock().unwrap();
    match tokens.iter().position(|t| *t == token as usize) {
        Some(i) => {
            tokens.swap_remove(i);
            drop(unsafe { Box::from_raw(token as *mut u8) });
            true
        }
        None => false,
    }
}

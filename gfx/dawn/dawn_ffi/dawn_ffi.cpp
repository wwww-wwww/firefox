// Firefox-owned C FFI surface over Dawn's native C++ API.
//
// This is the stable, exported boundary that the Rust bindings crate links
// against (see gfx/dawn/dawn.symbols). It is deliberately thin: it wraps
// Dawn's ref-counted C++ objects in opaque handles (void*) and forwards the
// calls the WebGPU replacement needs (adapter -> device -> buffer/texture ->
// command encoder -> render pass -> command buffer -> queue submit).
//
// Descriptors are the flat C-style WGPU* structs so the FFI is C-ABI-clean.
// The C++ wgpu:: descriptors have an identical layout (they interconvert via
// `operator const WGPU*Descriptor&()`), so the C-style pointer is reinterpreted
// to the C++ type at the API boundary.

#include <cstring>

#include "dawn/webgpu.h"
#include "dawn/dawn_proc_table.h"
#include "dawn/native/DawnNative.h"

#include "dawn/native/Adapter.h"
#include "dawn/native/BindGroup.h"
#include "dawn/native/BindGroupLayout.h"
#include "dawn/native/Buffer.h"
#include "dawn/native/CommandBuffer.h"
#include "dawn/native/CommandEncoder.h"
#include "dawn/native/ComputePassEncoder.h"
#include "dawn/native/ComputePipeline.h"
#include "dawn/native/Device.h"
#include "dawn/native/ExternalTexture.h"
#include "dawn/native/Instance.h"
#include "dawn/native/PipelineLayout.h"
#include "dawn/native/Queue.h"
#include "dawn/native/RenderPassEncoder.h"
#include "dawn/native/RenderPipeline.h"
#include "dawn/native/Sampler.h"
#include "dawn/native/ShaderModule.h"
#include "dawn/native/Texture.h"

#include "src/dawn/common/Ref.h"

#ifdef DAWN_ENABLE_BACKEND_D3D12
#  include "src/dawn/native/PhysicalDevice.h"
#  include "src/dawn/native/d3d12/QueueD3D12.h"
#  include "src/dawn/native/d3d12/SharedFenceD3D12.h"
#endif

// Dawn is a shared library and cannot directly reference symbols in the
// process image (a circular import on Windows). Async completions therefore
// dispatch through a function pointer that the host registers at startup
// via dawn_ffi_set_buffer_map_callback. The trampoline in
// dawn_ffi_buffer_map_async below calls into this pointer.
typedef void (*BufferMapCallback)(
    WGPUMapAsyncStatus status, WGPUStringView message, void* userdata1,
    void* userdata2);

typedef void (*QueueWorkDoneCallback)(
    WGPUQueueWorkDoneStatus status, WGPUStringView message, void* userdata1,
    void* userdata2);

typedef void (*PopErrorScopeCallback)(
    WGPUPopErrorScopeStatus status, WGPUErrorType type, WGPUStringView message,
    void* userdata1, void* userdata2);

// Resource kinds used by the flat bind-group entry structs below, understood
// by both this C++ side and the Rust client.
enum DawnFfiResourceKind {
  kDawnFfiResource_Buffer = 0,
  kDawnFfiResource_Sampler = 1,
  kDawnFfiResource_Texture = 2,
};

// A bind group layout entry, flattened so it is trivially copyable across the
// FFI. Only the chosen resource union arm's fields are meaningful.
typedef struct DawnFfiBindGroupLayoutEntry {
  uint32_t binding;
  uint32_t visibility;  // wgt ShaderStage bit flags
  uint32_t resource;   // DawnFfiResourceKind
  // Buffer arm.
  uint32_t buffer_has_array;
  uint32_t buffer_binding_type;  // wgt BufferBindingType
  // Sampler arm.
  uint32_t sampler_binding_type;  // wgt SamplerBindingType
  // Texture arm.
  uint32_t texture_sample_type;   // wgt TextureSampleType
  uint32_t texture_view_dimension;  // wgt TextureViewDimension
  uint32_t texture_multisampled;
} DawnFfiBindGroupLayoutEntry;

// A bind group entry, flattened across the FFI. `buffer` is the opaque
// dawn_ffi buffer handle for the buffer arm (may be null).
typedef struct DawnFfiBindGroupEntry {
  uint32_t binding;
  uint32_t resource;  // DawnFfiResourceKind
  void* buffer;       // dawn_ffi buffer handle when resource == Buffer
  uint64_t buffer_offset;
  uint64_t buffer_size;
  void* sampler;      // dawn_ffi sampler handle when resource == Sampler
  void* texture_view; // dawn_ffi texture view handle when resource == Texture
} DawnFfiBindGroupEntry;

namespace {

static BufferMapCallback g_buffer_map_callback = nullptr;
static QueueWorkDoneCallback g_queue_work_done_callback = nullptr;
static PopErrorScopeCallback g_pop_error_scope_callback = nullptr;

using InstanceRef = dawn::Ref<dawn::native::InstanceBase>;
using AdapterRef = dawn::Ref<dawn::native::AdapterBase>;
using DeviceRef = dawn::Ref<dawn::native::DeviceBase>;
using BufferRef = dawn::Ref<dawn::native::BufferBase>;
using TextureRef = dawn::Ref<dawn::native::TextureBase>;
using TextureViewRef = dawn::Ref<dawn::native::TextureViewBase>;
using ExternalTextureRef = dawn::Ref<dawn::native::ExternalTextureBase>;
using EncoderRef = dawn::Ref<dawn::native::CommandEncoder>;
using RenderPassRef = dawn::Ref<dawn::native::RenderPassEncoder>;
using RenderPipelineRef = dawn::Ref<dawn::native::RenderPipelineBase>;
using CommandBufferRef = dawn::Ref<dawn::native::CommandBufferBase>;
using QueueRef = dawn::Ref<dawn::native::QueueBase>;
using ShaderModuleRef = dawn::Ref<dawn::native::ShaderModuleBase>;
using PipelineLayoutRef = dawn::Ref<dawn::native::PipelineLayoutBase>;
using ComputePipelineRef = dawn::Ref<dawn::native::ComputePipelineBase>;
using BindGroupLayoutRef = dawn::Ref<dawn::native::BindGroupLayoutBase>;
using BindGroupRef = dawn::Ref<dawn::native::BindGroupBase>;
using SamplerRef = dawn::Ref<dawn::native::SamplerBase>;
using ComputePassRef = dawn::Ref<dawn::native::ComputePassEncoder>;

// The WebGPU spec resource types, as understood by the Rust client. We pass
// them across the FFI as plain u32 discriminants and re-map here into Dawn's
// own wgpu:: enumerants, so the client stays decoupled from the value space
// Dawn expects internally.

}  // namespace

extern "C" {

// --- Instance -----------------------------------------------------------

void* dawn_ffi_create_instance(void) {
  dawn::native::InstanceBase* instance = dawn::native::APICreateInstance(nullptr);
  if (!instance) {
    return nullptr;
  }
  return new InstanceRef(dawn::AcquireRef(instance));
}

void dawn_ffi_release_instance(void* instance) {
  delete static_cast<InstanceRef*>(instance);
}

int dawn_ffi_enumerate_adapters(void* instance, void** out, int maxCount) {
  if (!instance || !out || maxCount <= 0) {
    return 0;
  }
  auto& inst = *static_cast<InstanceRef*>(instance);
  std::vector<AdapterRef> adapters = inst->EnumerateAdapters(nullptr);
  int n = static_cast<int>(adapters.size());
  if (n > maxCount) {
    n = maxCount;
  }
  for (int i = 0; i < n; ++i) {
    out[i] = new AdapterRef(std::move(adapters[i]));
  }
  return n;
}

void dawn_ffi_release_adapter(void* adapter) {
  delete static_cast<AdapterRef*>(adapter);
}

// --- Device -------------------------------------------------------------

void* dawn_ffi_create_device(void* adapter, const char* label) {
  if (!adapter) {
    return nullptr;
  }
  auto& a = *static_cast<AdapterRef*>(adapter);
  dawn::native::DeviceDescriptor desc;
  if (label) {
    desc.label = dawn::native::StringView(label);
  }
  dawn::native::DeviceBase* device = a->APICreateDevice(&desc);
  if (!device) {
    return nullptr;
  }
  return new DeviceRef(dawn::AcquireRef(device));
}

void dawn_ffi_release_device(void* device) {
  delete static_cast<DeviceRef*>(device);
}

void* dawn_ffi_device_get_queue(void* device) {
  if (!device) {
    return nullptr;
  }
  auto& d = *static_cast<DeviceRef*>(device);
  dawn::native::QueueBase* queue = d->APIGetQueue();
  if (!queue) {
    return nullptr;
  }
  return new QueueRef(dawn::AcquireRef(queue));
}

// --- Buffer -------------------------------------------------------------

void* dawn_ffi_device_create_buffer(void* device, const char* label, uint64_t size, uint32_t usage, bool mapped_at_creation) {
  if (!device) {
    return nullptr;
  }
  auto& d = *static_cast<DeviceRef*>(device);
  dawn::native::BufferDescriptor desc;
  if (label) {
    desc.label = dawn::native::StringView(label);
  }
  desc.size = size;
  desc.usage = static_cast<wgpu::BufferUsage>(usage);
  desc.mappedAtCreation = mapped_at_creation;
  dawn::native::BufferBase* buffer = d->APICreateBuffer(&desc);
  if (!buffer) {
    return nullptr;
  }
  return new BufferRef(dawn::AcquireRef(buffer));
}

void dawn_ffi_release_buffer(void* buffer) {
  delete static_cast<BufferRef*>(buffer);
}

uint64_t dawn_ffi_buffer_size(void* buffer) {
  if (!buffer) {
    return 0;
  }
  return (*static_cast<BufferRef*>(buffer))->GetSize();
}

// Maps a buffer asynchronously. The C++ trampoline forwards the completion to
// dawn_ffi_buffer_map_callback (a Rust fn) which resolves the WebGPU promise.
// The host registers its completion trampoline here at startup. Stored as a
// process-global function pointer so the async path can dispatch without a
// direct (circular) import from this shared library into the host image.
void dawn_ffi_set_buffer_map_callback(BufferMapCallback callback) {
  g_buffer_map_callback = callback;
}

void dawn_ffi_set_queue_work_done_callback(QueueWorkDoneCallback callback) {
  g_queue_work_done_callback = callback;
}

void dawn_ffi_queue_on_submitted_work_done(void* queue, void* context) {
  if (!queue) {
    return;
  }
  auto& q = *static_cast<QueueRef*>(queue);
  WGPUQueueWorkDoneCallbackInfo callbackInfo = WGPU_QUEUE_WORK_DONE_CALLBACK_INFO_INIT;
  callbackInfo.mode = WGPUCallbackMode_AllowProcessEvents;
  callbackInfo.callback = [](WGPUQueueWorkDoneStatus status, WGPUStringView message,
                              void* u1, void* u2) {
    if (g_queue_work_done_callback) {
      g_queue_work_done_callback(status, message, u1, u2);
    }
  };
  callbackInfo.userdata1 = context;
  callbackInfo.userdata2 = nullptr;
  q->APIOnSubmittedWorkDone(callbackInfo);
}

void dawn_ffi_set_pop_error_scope_callback(PopErrorScopeCallback callback) {
  g_pop_error_scope_callback = callback;
}

void dawn_ffi_device_pop_error_scope(void* device, void* context) {
  if (!device) {
    return;
  }
  auto& d = *static_cast<DeviceRef*>(device);
  WGPUPopErrorScopeCallbackInfo callbackInfo = WGPU_POP_ERROR_SCOPE_CALLBACK_INFO_INIT;
  callbackInfo.mode = WGPUCallbackMode_AllowProcessEvents;
  callbackInfo.callback = [](WGPUPopErrorScopeStatus status, WGPUErrorType type,
                              WGPUStringView message, void* u1, void* u2) {
    if (g_pop_error_scope_callback) {
      g_pop_error_scope_callback(status, type, message, u1, u2);
    }
  };
  callbackInfo.userdata1 = context;
  callbackInfo.userdata2 = nullptr;
  d->APIPopErrorScope(callbackInfo);
}

void dawn_ffi_buffer_map_async(void* buffer, WGPUMapMode mode, uint64_t offset,
                               uint64_t size, void* context) {
  if (!buffer) {
    return;
  }
  auto& b = *static_cast<BufferRef*>(buffer);
  WGPUBufferMapCallbackInfo callbackInfo = WGPU_BUFFER_MAP_CALLBACK_INFO_INIT;
  callbackInfo.mode = WGPUCallbackMode_AllowProcessEvents;
  callbackInfo.callback = [](WGPUMapAsyncStatus status, WGPUStringView message,
                              void* u1, void* u2) {
    if (g_buffer_map_callback) {
      g_buffer_map_callback(status, message, u1, u2);
    }
  };
  callbackInfo.userdata1 = context;
  callbackInfo.userdata2 = nullptr;
  b->APIMapAsync(static_cast<wgpu::MapMode>(mode), static_cast<size_t>(offset),
                 size == 0 ? static_cast<size_t>(-1) : static_cast<size_t>(size),
                 callbackInfo);
}

void* dawn_ffi_buffer_get_mapped(void* buffer, uint64_t offset, uint64_t size) {
  if (!buffer) {
    return nullptr;
  }
  auto& b = *static_cast<BufferRef*>(buffer);
  return b->APIGetMappedRange(static_cast<size_t>(offset),
                              size == 0 ? static_cast<size_t>(-1)
                                         : static_cast<size_t>(size));
}

void dawn_ffi_buffer_unmap(void* buffer) {
  if (!buffer) {
    return;
  }
  auto& b = *static_cast<BufferRef*>(buffer);
  b->APIUnmap();
}

void dawn_ffi_buffer_write_mapped(void* buffer, uint64_t offset, const void* data,
                                  uint64_t size) {
  if (!buffer || !data) {
    return;
  }
  auto& b = *static_cast<BufferRef*>(buffer);
  b->APIWriteMappedRange(static_cast<size_t>(offset),
                         dawn::Span<const std::byte>(
                             static_cast<const std::byte*>(data),
                             static_cast<size_t>(size)));
}

void dawn_ffi_buffer_read_mapped(void* buffer, uint64_t offset, void* data,
                                 uint64_t size) {
  if (!buffer || !data) {
    return;
  }
  auto& b = *static_cast<BufferRef*>(buffer);
  b->APIReadMappedRange(static_cast<size_t>(offset),
                        dawn::Span<std::byte>(static_cast<std::byte*>(data),
                                              static_cast<size_t>(size)));
}

// Adapter info. out is a WGPUAdapterInfo* (C-style struct) that we fill in.
void dawn_ffi_adapter_get_info(void* adapter, void* out) {
  if (!adapter || !out) {
    return;
  }
  auto& a = *static_cast<AdapterRef*>(adapter);
  WGPUAdapterInfo info = {};
  a->APIGetInfo(reinterpret_cast<dawn::native::AdapterInfo*>(&info));
  *static_cast<WGPUAdapterInfo*>(out) = info;
}

// --- Texture ------------------------------------------------------------

void* dawn_ffi_device_create_texture(void* device, const char* label,
                                     uint32_t usage_bits, uint32_t dimension,
                                     uint64_t size_width, uint64_t size_height,
                                     uint64_t size_depth_or_array_layers,
                                     uint32_t format_bits, uint32_t mip_level_count,
                                     uint32_t sample_count) {
  if (!device) {
    return nullptr;
  }
  auto& d = *static_cast<DeviceRef*>(device);
  dawn::native::TextureDescriptor desc;
  if (label) {
    desc.label = dawn::native::StringView(label);
  }
  desc.usage = static_cast<wgpu::TextureUsage>(usage_bits);
  desc.dimension = static_cast<wgpu::TextureDimension>(dimension);
  desc.size.width = size_width;
  desc.size.height = size_height;
  desc.size.depthOrArrayLayers = size_depth_or_array_layers;
  desc.format = static_cast<wgpu::TextureFormat>(format_bits);
  desc.mipLevelCount = mip_level_count;
  desc.sampleCount = sample_count;
  dawn::native::TextureBase* texture = d->APICreateTexture(&desc);
  if (!texture) {
    return nullptr;
  }
  return new TextureRef(dawn::AcquireRef(texture));
}

void dawn_ffi_release_texture(void* texture) {
  delete static_cast<TextureRef*>(texture);
}

void* dawn_ffi_device_create_external_texture(void* device,
                                              const dawn::native::ExternalTextureDescriptor* descriptor) {
  if (!device) {
    return nullptr;
  }
  auto& d = *static_cast<DeviceRef*>(device);
  dawn::native::ExternalTextureBase* texture =
      d->APICreateExternalTexture(descriptor);
  if (!texture) {
    return nullptr;
  }
  return new ExternalTextureRef(dawn::AcquireRef(texture));
}

void dawn_ffi_release_external_texture(void* texture) {
  delete static_cast<ExternalTextureRef*>(texture);
}

// --- Command encoder ----------------------------------------------------

void* dawn_ffi_device_create_command_encoder(void* device) {
  if (!device) {
    return nullptr;
  }
  auto& d = *static_cast<DeviceRef*>(device);
  dawn::native::CommandEncoder* encoder = d->APICreateCommandEncoder(nullptr);
  if (!encoder) {
    return nullptr;
  }
  return new EncoderRef(dawn::AcquireRef(encoder));
}

void dawn_ffi_release_command_encoder(void* encoder) {
  delete static_cast<EncoderRef*>(encoder);
}

void dawn_ffi_encoder_push_debug_group(void* encoder, const char* group_label) {
  if (!encoder) {
    return;
  }
  auto& e = *static_cast<EncoderRef*>(encoder);
  e->APIPushDebugGroup(dawn::native::StringView(group_label));
}

void dawn_ffi_encoder_pop_debug_group(void* encoder) {
  if (!encoder) {
    return;
  }
  auto& e = *static_cast<EncoderRef*>(encoder);
  e->APIPopDebugGroup();
}

void dawn_ffi_encoder_insert_debug_marker(void* encoder, const char* marker) {
  if (!encoder) {
    return;
  }
  auto& e = *static_cast<EncoderRef*>(encoder);
  e->APIInsertDebugMarker(dawn::native::StringView(marker));
}

void* dawn_ffi_encoder_begin_render_pass(
    void* encoder, const WGPURenderPassDescriptor* desc) {
  if (!encoder) {
    return nullptr;
  }
  auto& e = *static_cast<EncoderRef*>(encoder);
  const dawn::native::RenderPassDescriptor* cppDesc =
      reinterpret_cast<const dawn::native::RenderPassDescriptor*>(desc);
  dawn::native::RenderPassEncoder* rpe = e->APIBeginRenderPass(cppDesc);
  if (!rpe) {
    return nullptr;
  }
  return new RenderPassRef(dawn::AcquireRef(rpe));
}

void dawn_ffi_release_render_pass_encoder(void* rpe) {
  if (!rpe) {
    return;
  }
  auto* ref = static_cast<RenderPassRef*>(rpe);
  (*ref)->APIEnd();
  delete ref;
}

void* dawn_ffi_encoder_finish(void* encoder) {
  if (!encoder) {
    return nullptr;
  }
  auto& e = *static_cast<EncoderRef*>(encoder);
  dawn::native::CommandBufferBase* cb = e->APIFinish(nullptr);
  if (!cb) {
    return nullptr;
  }
  return new CommandBufferRef(dawn::AcquireRef(cb));
}

void dawn_ffi_release_command_buffer(void* cb) {
  delete static_cast<CommandBufferRef*>(cb);
}

// --- Queue --------------------------------------------------------------

void dawn_ffi_release_queue(void* queue) {
  delete static_cast<QueueRef*>(queue);
}

void dawn_ffi_queue_submit(void* queue, const void** commands, int count) {
  if (!queue || !commands || count <= 0) {
    return;
  }
  std::vector<dawn::native::CommandBufferBase*> raw;
  raw.reserve(count);
  for (int i = 0; i < count; ++i) {
    CommandBufferRef* ref = static_cast<CommandBufferRef*>(const_cast<void*>(commands[i]));
    raw.push_back((*ref).Get());
  }
  auto& q = *static_cast<QueueRef*>(queue);
  q->APISubmit(dawn::Span<dawn::native::CommandBufferBase* const>(raw.data(), raw.size()));
}

// --- Error scope --------------------------------------------------------

void dawn_ffi_device_push_error_scope(void* device, uint32_t filter) {
  if (!device) {
    return;
  }
  auto& d = *static_cast<DeviceRef*>(device);
  d->APIPushErrorScope(static_cast<wgpu::ErrorFilter>(filter));
}

// --- Shader module ------------------------------------------------------

// The WGSL source rides in a chained struct (dawn::native::ShaderSourceWGSL)
// referenced by the descriptor's nextInChain pointer.
void* dawn_ffi_device_create_shader_module(void* device, const char* label,
                                           const char* code, uint32_t code_len) {
  if (!device || !code) {
    return nullptr;
  }
  auto& d = *static_cast<DeviceRef*>(device);
  dawn::native::ShaderSourceWGSL source;
  source.code = dawn::native::StringView(code, code_len);
  dawn::native::ShaderModuleDescriptor desc;
  desc.nextInChain = &source;
  if (label) {
    desc.label = dawn::native::StringView(label);
  }
  dawn::native::ShaderModuleBase* sm = d->APICreateShaderModule(&desc);
  if (!sm) {
    return nullptr;
  }
  return new ShaderModuleRef(dawn::AcquireRef(sm));
}

void dawn_ffi_release_shader_module(void* sm) {
  delete static_cast<ShaderModuleRef*>(sm);
}

// The opaque handle fields (`layout`, `module`) can't be filled by Rust (they're
// Dawn handles Rust only holds wrapped), so they come in as separate arguments.
void* dawn_ffi_device_create_render_pipeline(void* device,
                                             const WGPURenderPipelineDescriptor* desc,
                                             void* pipeline_layout, void* vertex_module,
                                             void* fragment_module) {
  if (!device || !desc) {
    return nullptr;
  }
  auto& d = *static_cast<DeviceRef*>(device);

  // Dawn generates `FromAPI` for every structure pair whose layout it guarantees
  // identical (see the layout comment in `utils/dawn_span.h`), so this cast is
  // the generated, intended conversion -- not a hand-written one.
  dawn::native::RenderPipelineDescriptor native = *dawn::native::FromAPI(desc);

  if (pipeline_layout) {
    native.layout = (*static_cast<PipelineLayoutRef*>(pipeline_layout)).Get();
  }
  native.vertex.module =
      vertex_module ? (*static_cast<ShaderModuleRef*>(vertex_module)).Get() : nullptr;

  // `fragment` is a pointer to the C struct's memory, so patching its module in
  // place would write through a const pointer into Rust-owned memory. Copy the
  // state out and point at the copy instead.
  dawn::native::FragmentState frag;
  if (desc->fragment) {
    frag = *dawn::native::FromAPI(desc->fragment);
    if (fragment_module) {
      frag.module = (*static_cast<ShaderModuleRef*>(fragment_module)).Get();
    }
    native.fragment = &frag;
  } else {
    native.fragment = nullptr;
  }

  dawn::native::RenderPipelineBase* pipeline = d->APICreateRenderPipeline(&native);
  if (!pipeline) {
    return nullptr;
  }
  return new RenderPipelineRef(dawn::AcquireRef(pipeline));
}

void dawn_ffi_release_render_pipeline(void* pipeline) {
  delete static_cast<RenderPipelineRef*>(pipeline);
}

// --- Pipeline layout ----------------------------------------------------

void* dawn_ffi_device_create_pipeline_layout(void* device, const char* label,
                                            const void** layouts, int count) {
  if (!device) {
    return nullptr;
  }
  auto& d = *static_cast<DeviceRef*>(device);
  std::vector<WGPUBindGroupLayout> raw;
  raw.reserve(count > 0 ? count : 0);
  for (int i = 0; i < count && layouts; ++i) {
    auto* ref = static_cast<BindGroupLayoutRef*>(const_cast<void*>(layouts[i]));
    raw.push_back(reinterpret_cast<WGPUBindGroupLayout>(static_cast<void*>(
        (*ref).Get())));
  }
  WGPUPipelineLayoutDescriptor desc = {};
  if (label) {
    desc.label = {label, std::strlen(label)};
  }
  desc.bindGroupLayoutCount = raw.size();
  desc.bindGroupLayouts = raw.data();
  dawn::native::PipelineLayoutBase* pl = d->APICreatePipelineLayout(
      reinterpret_cast<const dawn::native::PipelineLayoutDescriptor*>(&desc));
  if (!pl) {
    return nullptr;
  }
  return new PipelineLayoutRef(dawn::AcquireRef(pl));
}

void dawn_ffi_release_pipeline_layout(void* pl) {
  delete static_cast<PipelineLayoutRef*>(pl);
}

// --- Bind group layout --------------------------------------------------

void* dawn_ffi_device_create_bind_group_layout(
    void* device, const char* label, const DawnFfiBindGroupLayoutEntry* entries,
    int count) {
  if (!device) {
    return nullptr;
  }
  auto& d = *static_cast<DeviceRef*>(device);
  std::vector<WGPUBindGroupLayoutEntry> cEntries;
  cEntries.reserve(count > 0 ? count : 0);
  for (int i = 0; i < count && entries; ++i) {
    const DawnFfiBindGroupLayoutEntry& e = entries[i];
    WGPUBindGroupLayoutEntry ce = {};
    ce.binding = e.binding;
    ce.visibility = static_cast<WGPUShaderStage>(e.visibility);
    if (e.resource == kDawnFfiResource_Buffer) {
      ce.buffer.type = static_cast<WGPUBufferBindingType>(e.buffer_binding_type);
      ce.buffer.hasDynamicOffset = e.buffer_has_array ? 1 : 0;
    } else if (e.resource == kDawnFfiResource_Sampler) {
      ce.sampler.type = static_cast<WGPUSamplerBindingType>(e.sampler_binding_type);
    } else if (e.resource == kDawnFfiResource_Texture) {
      ce.texture.sampleType =
          static_cast<WGPUTextureSampleType>(e.texture_sample_type);
      ce.texture.viewDimension =
          static_cast<WGPUTextureViewDimension>(e.texture_view_dimension);
      ce.texture.multisampled = e.texture_multisampled ? 1 : 0;
    }
    cEntries.push_back(ce);
  }
  WGPUBindGroupLayoutDescriptor desc = {};
  if (label) {
    desc.label = {label, std::strlen(label)};
  }
  desc.entryCount = cEntries.size();
  desc.entries = cEntries.data();
  dawn::native::BindGroupLayoutBase* bgl = d->APICreateBindGroupLayout(
      reinterpret_cast<const dawn::native::BindGroupLayoutDescriptor*>(&desc));
  if (!bgl) {
    return nullptr;
  }
  return new BindGroupLayoutRef(dawn::AcquireRef(bgl));
}

void dawn_ffi_release_bind_group_layout(void* bgl) {
  delete static_cast<BindGroupLayoutRef*>(bgl);
}

// --- Bind group ---------------------------------------------------------

void* dawn_ffi_device_create_bind_group(void* device, void* bgl,
                                        const DawnFfiBindGroupEntry* entries,
                                        int count) {
  if (!device) {
    return nullptr;
  }
  auto& d = *static_cast<DeviceRef*>(device);
  auto* layoutRef = static_cast<BindGroupLayoutRef*>(bgl);
  std::vector<WGPUBindGroupEntry> cEntries;
  cEntries.reserve(count > 0 ? count : 0);
  for (int i = 0; i < count && entries; ++i) {
    const DawnFfiBindGroupEntry& e = entries[i];
    WGPUBindGroupEntry ce = {};
    ce.binding = e.binding;
    if (e.resource == kDawnFfiResource_Buffer && e.buffer) {
      ce.buffer = reinterpret_cast<WGPUBuffer>(static_cast<void*>(
          (*static_cast<BufferRef*>(e.buffer)).Get()));
      ce.offset = e.buffer_offset;
      ce.size = e.buffer_size == 0 ? WGPU_WHOLE_SIZE : e.buffer_size;
    } else if (e.resource == kDawnFfiResource_Sampler && e.sampler) {
      ce.sampler = reinterpret_cast<WGPUSampler>(static_cast<void*>(
          (*static_cast<SamplerRef*>(e.sampler)).Get()));
    }
    // Texture-view bindings are not yet supported through the flattened FFI
    // surface; they produce an empty entry for now (known limitation).
    cEntries.push_back(ce);
  }
  WGPUBindGroupDescriptor desc = {};
  desc.layout = reinterpret_cast<WGPUBindGroupLayout>(static_cast<void*>(
      (*layoutRef).Get()));
  desc.entryCount = cEntries.size();
  desc.entries = cEntries.data();
  dawn::native::BindGroupBase* bg = d->APICreateBindGroup(
      reinterpret_cast<const dawn::native::BindGroupDescriptor*>(&desc));
  if (!bg) {
    return nullptr;
  }
  return new BindGroupRef(dawn::AcquireRef(bg));
}

void dawn_ffi_release_bind_group(void* bg) {
  delete static_cast<BindGroupRef*>(bg);
}

// --- Sampler ------------------------------------------------------------

void* dawn_ffi_device_create_sampler(void* device, const char* label, uint32_t address_mode_u,
                                     uint32_t address_mode_v, uint32_t address_mode_w,
                                     uint32_t mag_filter, uint32_t min_filter,
                                     uint32_t mipmap_filter, float lod_min_clamp,
                                     float lod_max_clamp, uint32_t compare,
                                     uint16_t max_anisotropy) {
  if (!device) {
    return nullptr;
  }
  auto& d = *static_cast<DeviceRef*>(device);
  dawn::native::SamplerDescriptor desc;
  if (label) {
    desc.label = dawn::native::StringView(label);
  }
  desc.addressModeU = static_cast<wgpu::AddressMode>(address_mode_u);
  desc.addressModeV = static_cast<wgpu::AddressMode>(address_mode_v);
  desc.addressModeW = static_cast<wgpu::AddressMode>(address_mode_w);
  desc.magFilter = static_cast<wgpu::FilterMode>(mag_filter);
  desc.minFilter = static_cast<wgpu::FilterMode>(min_filter);
  desc.mipmapFilter = static_cast<wgpu::MipmapFilterMode>(mipmap_filter);
  desc.lodMinClamp = lod_min_clamp;
  desc.lodMaxClamp = lod_max_clamp;
  desc.compare = static_cast<wgpu::CompareFunction>(compare);
  desc.maxAnisotropy = max_anisotropy;
  dawn::native::SamplerBase* sampler = d->APICreateSampler(&desc);
  if (!sampler) {
    return nullptr;
  }
  return new SamplerRef(dawn::AcquireRef(sampler));
}

void dawn_ffi_release_sampler(void* sampler) {
  delete static_cast<SamplerRef*>(sampler);
}

// --- Compute pipeline ---------------------------------------------------

void* dawn_ffi_device_create_compute_pipeline(void* device, const char* label, void* module,
                                             void* pipeline_layout, const char* entry_point) {
  if (!device) {
    return nullptr;
  }
  auto& d = *static_cast<DeviceRef*>(device);
  auto* moduleRef = static_cast<ShaderModuleRef*>(module);
  auto* layoutRef = static_cast<PipelineLayoutRef*>(pipeline_layout);
  dawn::native::ComputePipelineDescriptor desc;
  if (label) {
    desc.label = dawn::native::StringView(label);
  }
  desc.layout = (*layoutRef).Get();
  desc.compute.module = (*moduleRef).Get();
  if (entry_point) {
    desc.compute.entryPoint = dawn::native::StringView(entry_point);
  }
  dawn::native::ComputePipelineBase* cp = d->APICreateComputePipeline(&desc);
  if (!cp) {
    return nullptr;
  }
  return new ComputePipelineRef(dawn::AcquireRef(cp));
}

void dawn_ffi_release_compute_pipeline(void* cp) {
  delete static_cast<ComputePipelineRef*>(cp);
}

// --- Compute pass -------------------------------------------------------

void* dawn_ffi_encoder_begin_compute_pass(void* encoder, const char* label) {
  if (!encoder) {
    return nullptr;
  }
  auto& e = *static_cast<EncoderRef*>(encoder);
  dawn::native::ComputePassDescriptor desc;
  if (label) {
    desc.label = dawn::native::StringView(label);
  }
  dawn::native::ComputePassEncoder* cpe = e->APIBeginComputePass(&desc);
  if (!cpe) {
    return nullptr;
  }
  return new ComputePassRef(dawn::AcquireRef(cpe));
}

void dawn_ffi_release_compute_pass_encoder(void* cpe) {
  if (!cpe) {
    return;
  }
  auto* ref = static_cast<ComputePassRef*>(cpe);
  (*ref)->APIEnd();
  delete ref;
}

void dawn_ffi_compute_pass_encoder_set_pipeline(void* cpe, void* pipeline) {
  if (!cpe) {
    return;
  }
  auto* ref = static_cast<ComputePassRef*>(cpe);
  auto* pipelineRef = static_cast<ComputePipelineRef*>(pipeline);
  (*ref)->APISetPipeline((*pipelineRef).Get());
}

void dawn_ffi_compute_pass_encoder_set_bind_group(void* cpe, uint32_t group_index,
                                                 void* bind_group) {
  if (!cpe) {
    return;
  }
  auto* ref = static_cast<ComputePassRef*>(cpe);
  dawn::native::BindGroupBase* bg = nullptr;
  if (bind_group) {
    bg = (*static_cast<BindGroupRef*>(bind_group)).Get();
  }
  (*ref)->APISetBindGroup(group_index, bg);
}

void dawn_ffi_compute_pass_encoder_dispatch_workgroups(void* cpe, uint32_t x, uint32_t y,
                                                      uint32_t z) {
  if (!cpe) {
    return;
  }
  auto* ref = static_cast<ComputePassRef*>(cpe);
  (*ref)->APIDispatchWorkgroups(x, y, z);
}

void dawn_ffi_compute_pass_encoder_dispatch_workgroups_indirect(void* cpe, void* buffer,
                                                               uint64_t offset) {
  if (!cpe || !buffer) {
    return;
  }
  auto* ref = static_cast<ComputePassRef*>(cpe);
  auto* bufRef = static_cast<BufferRef*>(buffer);
  (*ref)->APIDispatchWorkgroupsIndirect((*bufRef).Get(), offset);
}

// --- Render pass encoder imperative methods ---
// These operate on RenderPassEncoder (inheriting the draw/set methods from
// RenderEncoderBase). The C++ object model drives the render pass directly.

void dawn_ffi_render_pass_encoder_set_viewport(void* rpe, float x, float y, float width,
                                               float height, float min_depth, float max_depth) {
  if (!rpe) {
    return;
  }
  auto* ref = static_cast<RenderPassRef*>(rpe);
  (*ref)->APISetViewport(x, y, width, height, min_depth, max_depth);
}

void dawn_ffi_render_pass_encoder_set_scissor_rect(void* rpe, uint32_t x, uint32_t y,
                                                  uint32_t width, uint32_t height) {
  if (!rpe) {
    return;
  }
  auto* ref = static_cast<RenderPassRef*>(rpe);
  (*ref)->APISetScissorRect(x, y, width, height);
}

void dawn_ffi_render_pass_encoder_set_blend_constant(void* rpe, double r, double g, double b,
                                                     double a) {
  if (!rpe) {
    return;
  }
  auto* ref = static_cast<RenderPassRef*>(rpe);
  dawn::native::Color color;
  color.r = r;
  color.g = g;
  color.b = b;
  color.a = a;
  (*ref)->APISetBlendConstant(&color);
}

void dawn_ffi_render_pass_encoder_set_stencil_reference(void* rpe, uint32_t value) {
  if (!rpe) {
    return;
  }
  auto* ref = static_cast<RenderPassRef*>(rpe);
  (*ref)->APISetStencilReference(value);
}

void dawn_ffi_render_pass_encoder_set_pipeline(void* rpe, void* pipeline) {
  if (!rpe) {
    return;
  }
  auto* ref = static_cast<RenderPassRef*>(rpe);
  auto* pipelineRef = static_cast<RenderPipelineRef*>(pipeline);
  (*ref)->APISetPipeline((*pipelineRef).Get());
}

void dawn_ffi_render_pass_encoder_set_bind_group(void* rpe, uint32_t group_index, void* bind_group) {
  if (!rpe) {
    return;
  }
  auto* ref = static_cast<RenderPassRef*>(rpe);
  auto* bgRef = static_cast<BindGroupRef*>(bind_group);
  (*ref)->APISetBindGroup(group_index, (*bgRef).Get());
}

void dawn_ffi_render_pass_encoder_set_vertex_buffer(void* rpe, uint32_t slot, void* buffer,
                                                   uint64_t offset, uint64_t size) {
  if (!rpe) {
    return;
  }
  auto* ref = static_cast<RenderPassRef*>(rpe);
  auto* bufRef = static_cast<BufferRef*>(buffer);
  (*ref)->APISetVertexBuffer(slot, (*bufRef).Get(), offset, size);
}

void dawn_ffi_render_pass_encoder_set_index_buffer(void* rpe, void* buffer, uint32_t index_format,
                                                  uint64_t offset, uint64_t size) {
  if (!rpe || !buffer) {
    return;
  }
  auto* ref = static_cast<RenderPassRef*>(rpe);
  auto* bufRef = static_cast<BufferRef*>(buffer);
  wgpu::IndexFormat fmt =
      (index_format == 2) ? wgpu::IndexFormat::Uint32 : wgpu::IndexFormat::Uint16;
  (*ref)->APISetIndexBuffer((*bufRef).Get(), fmt, offset, size);
}

void dawn_ffi_render_pass_encoder_draw(void* rpe, uint32_t vertex_count, uint32_t instance_count,
                                       uint32_t first_vertex, uint32_t first_instance) {
  if (!rpe) {
    return;
  }
  auto* ref = static_cast<RenderPassRef*>(rpe);
  (*ref)->APIDraw(vertex_count, instance_count, first_vertex, first_instance);
}

void dawn_ffi_render_pass_encoder_draw_indexed(void* rpe, uint32_t index_count,
                                              uint32_t instance_count, uint32_t first_index,
                                              int32_t base_vertex, uint32_t first_instance) {
  if (!rpe) {
    return;
  }
  auto* ref = static_cast<RenderPassRef*>(rpe);
  (*ref)->APIDrawIndexed(index_count, instance_count, first_index, base_vertex, first_instance);
}

void dawn_ffi_render_pass_encoder_draw_indirect(void* rpe, void* buffer, uint64_t offset) {
  if (!rpe || !buffer) {
    return;
  }
  auto* ref = static_cast<RenderPassRef*>(rpe);
  auto* bufRef = static_cast<BufferRef*>(buffer);
  (*ref)->APIDrawIndirect((*bufRef).Get(), offset);
}

void dawn_ffi_render_pass_encoder_draw_indexed_indirect(void* rpe, void* buffer, uint64_t offset) {
  if (!rpe || !buffer) {
    return;
  }
  auto* ref = static_cast<RenderPassRef*>(rpe);
  auto* bufRef = static_cast<BufferRef*>(buffer);
  (*ref)->APIDrawIndexedIndirect((*bufRef).Get(), offset);
}

void dawn_ffi_render_pass_encoder_begin_occlusion_query(void* rpe, uint32_t index) {
  if (!rpe) {
    return;
  }
  auto* ref = static_cast<RenderPassRef*>(rpe);
  (*ref)->APIBeginOcclusionQuery(index);
}

void dawn_ffi_render_pass_encoder_end_occlusion_query(void* rpe) {
  if (!rpe) {
    return;
  }
  auto* ref = static_cast<RenderPassRef*>(rpe);
  (*ref)->APIEndOcclusionQuery();
}

// --- Texture views ---
// Create a texture view on a texture. Individual fields are passed so the
// Rust side does not need to build the C-style descriptor (which carries a
// StringView label); the C++ side constructs the native descriptor directly.
void* dawn_ffi_device_create_texture_view(void* device, void* texture, const char* label,
                                          uint32_t format, uint32_t dimension,
                                          uint32_t base_mip_level, uint32_t mip_level_count,
                                          uint32_t base_array_layer,
                                          uint32_t array_layer_count, uint32_t aspect,
                                          uint32_t usage) {
  (void)device;
  (void)label;
  if (!texture) {
    return nullptr;
  }
  auto& tex = *static_cast<TextureRef*>(texture);
  dawn::native::TextureViewDescriptor desc;
  desc.format = static_cast<wgpu::TextureFormat>(format);
  desc.dimension = static_cast<wgpu::TextureViewDimension>(dimension);
  desc.baseMipLevel = base_mip_level;
  desc.mipLevelCount = mip_level_count;
  desc.baseArrayLayer = base_array_layer;
  desc.arrayLayerCount = array_layer_count;
  desc.aspect = static_cast<wgpu::TextureAspect>(aspect);
  desc.usage = static_cast<wgpu::TextureUsage>(usage);
  dawn::native::TextureViewBase* view = tex->APICreateView(&desc);
  if (!view) {
    return nullptr;
  }
  return new TextureViewRef(dawn::AcquireRef(view));
}

// The Dawn C proc table. Rust drives Dawn directly through this table.
const DawnProcTable* dawn_ffi_get_procs(void) {
  return &dawn::native::GetProcs();
}

// Returns a new shared handle, owned by the caller, to the fence that the
// device's queue signals with the serial of each submission. Returns null if
// the backend isn't D3D12.
void* dawn_ffi_device_create_queue_fence_handle(WGPUDevice device) {
#ifdef DAWN_ENABLE_BACKEND_D3D12
  auto* d = dawn::native::FromAPI(device);
  if (d->GetPhysicalDevice()->GetBackendType() != wgpu::BackendType::D3D12) {
    return nullptr;
  }
  auto* queue = static_cast<dawn::native::d3d12::Queue*>(d->GetQueue());
  const auto& fence = queue->GetSharedFence();
  if (!fence) {
    return nullptr;
  }
  HANDLE handle = nullptr;
  if (!::DuplicateHandle(::GetCurrentProcess(), fence->GetSystemHandle().Get(),
                         ::GetCurrentProcess(), &handle, 0, FALSE,
                         DUPLICATE_SAME_ACCESS)) {
    return nullptr;
  }
  return handle;
#else
  return nullptr;
#endif
}

uint64_t dawn_ffi_queue_get_last_submitted_serial(WGPUQueue queue) {
  return uint64_t(dawn::native::FromAPI(queue)->GetLastSubmittedCommandSerial());
}

}  // extern "C"

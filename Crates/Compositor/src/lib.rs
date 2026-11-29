#![allow(non_snake_case)]

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use ash::vk;
use smithay::{
    backend::{
        drm::DrmDeviceFd,
        input::{
            AbsolutePositionEvent, Axis, AxisSource, ButtonState, Event, InputBackend, InputEvent, InputTime, KeyState,
            KeyboardKeyEvent, PointerAxisEvent, PointerButtonEvent, PointerMotionEvent,
        },
        libinput::{LibinputInputBackend, LibinputSessionInterface},
        renderer::utils::{CommitCounter, RendererSurfaceStateUserData, on_commit_buffer_handler},
        session::{Event as SessionEvent, Session, libseat::LibSeatSession},
        udev::{all_gpus, primary_gpu},
    },
    desktop::{Space, Window, WindowSurfaceType},
    input::{
        Seat, SeatHandler, SeatState,
        keyboard::{FilterResult, Keysym},
        pointer::{AxisFrame, ButtonEvent, MotionEvent},
    },
    output::{Mode as OutputMode, Output, PhysicalProperties},
    reexports::{
        calloop::{EventLoop, Interest, LoopSignal, Mode, PostAction, generic::Generic},
        drm::{
            buffer::{Buffer, DrmFourcc},
            control::{
                Device as ControlDevice, Event as DrmEvent, ModeTypeFlags, PageFlipFlags, connector, crtc,
                dumbbuffer::DumbBuffer, framebuffer,
            },
        },
        input::Libinput,
        rustix::fs::OFlags,
        wayland_server::{
            Client, Display, DisplayHandle, Resource,
            backend::{ClientData, ClientId, DisconnectReason, ObjectId},
            protocol::{wl_buffer, wl_seat, wl_shm, wl_surface::WlSurface},
        },
    },
    utils::{DeviceFd, Logical, Point, SERIAL_COUNTER, Serial},
    wayland::{
        buffer::BufferHandler,
        compositor::{
            CompositorClientState, CompositorHandler, CompositorState, TraversalAction, with_states,
            with_surface_tree_downward,
        },
        output::{OutputHandler, OutputManagerState},
        shell::xdg::{
            PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState, XdgToplevelSurfaceData,
        },
        pointer_constraints::PointerConstraintsHandler,
        shm::{BufferData, ShmHandler, ShmState, with_buffer_contents},
        socket::ListeningSocketSource,
    },
};

const BACKGROUND: [f32; 4] = [0.22, 0.22, 0.22, 1.0];
const STAGING: u64 = 64 << 20;

pub struct Compositor;

impl Subsystem_for_Arxumbra::Extension for Compositor {
    fn Start(self) {
        let mut event_loop: EventLoop<'static, State> = EventLoop::try_new().unwrap();
        let mut state = State::new(&mut event_loop, Display::new().unwrap());
        event_loop
            .run(None, &mut state, |state| {
                state.space.refresh();
                state.display_handle.flush_clients().ok();
            })
            .unwrap();
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Key {
    White,
    Surface(ObjectId),
    #[cfg(test)]
    Test(u32),
}

struct Texture {
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    set: vk::DescriptorSet,
    width: u32,
    height: u32,
    opaque: bool,
    commit: Option<CommitCounter>,
    used: bool,
}

struct Gpu {
    _entry: ash::Entry,
    instance: ash::Instance,
    device: ash::Device,
    queue: vk::Queue,
    memory: vk::PhysicalDeviceMemoryProperties,
    pool: vk::CommandPool,
    cmd: vk::CommandBuffer,
    fence: vk::Fence,
    width: u32,
    height: u32,
    target: (vk::Image, vk::DeviceMemory, vk::ImageView),
    readback: (vk::Buffer, vk::DeviceMemory, *const u8),
    staging: (vk::Buffer, vk::DeviceMemory, *mut u8),
    cursor: u64,
    set_layout: vk::DescriptorSetLayout,
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    descriptors: vk::DescriptorPool,
    sampler: vk::Sampler,
    textures: HashMap<Key, Texture>,
    uploads: Vec<(Key, u64, u32)>,
    quads: Vec<(Key, [f32; 8])>,
}

impl Gpu {
    fn new(width: u32, height: u32) -> Gpu {
        unsafe {
            let entry = ash::Entry::load().unwrap();
            let application = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
            let instance = entry
                .create_instance(&vk::InstanceCreateInfo::default().application_info(&application), None)
                .unwrap();
            let (physical, family) = instance
                .enumerate_physical_devices()
                .unwrap()
                .into_iter()
                .filter(|physical| instance.get_physical_device_properties(*physical).api_version >= vk::API_VERSION_1_3)
                .filter_map(|physical| {
                    instance
                        .get_physical_device_queue_family_properties(physical)
                        .iter()
                        .position(|family| family.queue_flags.contains(vk::QueueFlags::GRAPHICS))
                        .map(|family| (physical, family as u32))
                })
                .min_by_key(|(physical, _)| match instance.get_physical_device_properties(*physical).device_type {
                    vk::PhysicalDeviceType::DISCRETE_GPU => 0,
                    vk::PhysicalDeviceType::INTEGRATED_GPU => 1,
                    vk::PhysicalDeviceType::VIRTUAL_GPU => 2,
                    vk::PhysicalDeviceType::CPU => 3,
                    _ => 4,
                })
                .unwrap();
            let priorities = [1.0f32];
            let queues = [vk::DeviceQueueCreateInfo::default()
                .queue_family_index(family)
                .queue_priorities(&priorities)];
            let mut features = vk::PhysicalDeviceVulkan13Features::default()
                .dynamic_rendering(true)
                .synchronization2(true);
            let device = instance
                .create_device(
                    physical,
                    &vk::DeviceCreateInfo::default()
                        .queue_create_infos(&queues)
                        .push_next(&mut features),
                    None,
                )
                .unwrap();
            let queue = device.get_device_queue(family, 0);
            let memory = instance.get_physical_device_memory_properties(physical);
            let pool = device
                .create_command_pool(
                    &vk::CommandPoolCreateInfo::default()
                        .queue_family_index(family)
                        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                    None,
                )
                .unwrap();
            let cmd = device
                .allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(pool)
                        .level(vk::CommandBufferLevel::PRIMARY)
                        .command_buffer_count(1),
                )
                .unwrap()[0];
            let fence = device.create_fence(&vk::FenceCreateInfo::default(), None).unwrap();

            let mut gpu = Gpu {
                _entry: entry,
                instance,
                device,
                queue,
                memory,
                pool,
                cmd,
                fence,
                width,
                height,
                target: Default::default(),
                readback: (vk::Buffer::null(), vk::DeviceMemory::null(), std::ptr::null()),
                staging: (vk::Buffer::null(), vk::DeviceMemory::null(), std::ptr::null_mut()),
                cursor: 0,
                set_layout: vk::DescriptorSetLayout::null(),
                layout: vk::PipelineLayout::null(),
                pipeline: vk::Pipeline::null(),
                descriptors: vk::DescriptorPool::null(),
                sampler: vk::Sampler::null(),
                textures: HashMap::new(),
                uploads: Vec::new(),
                quads: Vec::new(),
            };

            let image = gpu.image(
                width,
                height,
                vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC,
                true,
            );
            gpu.target = image;
            let readback = gpu.buffer(
                width as u64 * height as u64 * 4,
                vk::BufferUsageFlags::TRANSFER_DST,
                vk::MemoryPropertyFlags::HOST_VISIBLE
                    | vk::MemoryPropertyFlags::HOST_COHERENT
                    | vk::MemoryPropertyFlags::HOST_CACHED,
            );
            gpu.readback = (readback.0, readback.1, readback.2 as *const u8);
            gpu.staging = gpu.buffer(
                STAGING,
                vk::BufferUsageFlags::TRANSFER_SRC,
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            );

            gpu.sampler = gpu
                .device
                .create_sampler(
                    &vk::SamplerCreateInfo::default()
                        .mag_filter(vk::Filter::LINEAR)
                        .min_filter(vk::Filter::LINEAR)
                        .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE),
                    None,
                )
                .unwrap();
            gpu.set_layout = gpu
                .device
                .create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&[vk::DescriptorSetLayoutBinding::default()
                        .binding(0)
                        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                        .descriptor_count(1)
                        .stage_flags(vk::ShaderStageFlags::FRAGMENT)]),
                    None,
                )
                .unwrap();
            gpu.descriptors = gpu
                .device
                .create_descriptor_pool(
                    &vk::DescriptorPoolCreateInfo::default()
                        .flags(vk::DescriptorPoolCreateFlags::FREE_DESCRIPTOR_SET)
                        .max_sets(4096)
                        .pool_sizes(&[vk::DescriptorPoolSize {
                            ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
                            descriptor_count: 4096,
                        }]),
                    None,
                )
                .unwrap();
            gpu.layout = gpu
                .device
                .create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default()
                        .set_layouts(&[gpu.set_layout])
                        .push_constant_ranges(&[vk::PushConstantRange {
                            stage_flags: vk::ShaderStageFlags::VERTEX,
                            offset: 0,
                            size: 32,
                        }]),
                    None,
                )
                .unwrap();

            let vertex: &[u32] = &[
            0x07230203, 0x00010600, 0x0008000b, 0x0000003b, 0x00000000, 0x00020011, 0x00000001, 0x0006000b,
            0x00000001, 0x4c534c47, 0x6474732e, 0x3035342e, 0x00000000, 0x0003000e, 0x00000000, 0x00000001,
            0x0009000f, 0x00000000, 0x00000004, 0x6e69616d, 0x00000000, 0x0000000c, 0x0000001c, 0x00000020,
            0x00000032, 0x00030003, 0x00000002, 0x000001c2, 0x00040005, 0x00000004, 0x6e69616d, 0x00000000,
            0x00060005, 0x0000000c, 0x565f6c67, 0x65747265, 0x646e4978, 0x00007865, 0x00060005, 0x0000001a,
            0x505f6c67, 0x65567265, 0x78657472, 0x00000000, 0x00060006, 0x0000001a, 0x00000000, 0x505f6c67,
            0x7469736f, 0x006e6f69, 0x00070006, 0x0000001a, 0x00000001, 0x505f6c67, 0x746e696f, 0x657a6953,
            0x00000000, 0x00070006, 0x0000001a, 0x00000002, 0x435f6c67, 0x4470696c, 0x61747369, 0x0065636e,
            0x00070006, 0x0000001a, 0x00000003, 0x435f6c67, 0x446c6c75, 0x61747369, 0x0065636e, 0x00030005,
            0x0000001c, 0x00000000, 0x00030005, 0x0000001e, 0x00000050, 0x00050006, 0x0000001e, 0x00000000,
            0x74636572, 0x00000000, 0x00040006, 0x0000001e, 0x00000001, 0x00637273, 0x00030005, 0x00000020,
            0x00000070, 0x00030005, 0x00000032, 0x00007675, 0x00040047, 0x0000000c, 0x0000000b, 0x0000002a,
            0x00030047, 0x0000001a, 0x00000002, 0x00050048, 0x0000001a, 0x00000000, 0x0000000b, 0x00000000,
            0x00050048, 0x0000001a, 0x00000001, 0x0000000b, 0x00000001, 0x00050048, 0x0000001a, 0x00000002,
            0x0000000b, 0x00000003, 0x00050048, 0x0000001a, 0x00000003, 0x0000000b, 0x00000004, 0x00030047,
            0x0000001e, 0x00000002, 0x00050048, 0x0000001e, 0x00000000, 0x00000023, 0x00000000, 0x00050048,
            0x0000001e, 0x00000001, 0x00000023, 0x00000010, 0x00040047, 0x00000032, 0x0000001e, 0x00000000,
            0x00020013, 0x00000002, 0x00030021, 0x00000003, 0x00000002, 0x00030016, 0x00000006, 0x00000020,
            0x00040017, 0x00000007, 0x00000006, 0x00000002, 0x00040015, 0x0000000a, 0x00000020, 0x00000001,
            0x00040020, 0x0000000b, 0x00000001, 0x0000000a, 0x0004003b, 0x0000000b, 0x0000000c, 0x00000001,
            0x0004002b, 0x0000000a, 0x0000000e, 0x00000001, 0x00040017, 0x00000016, 0x00000006, 0x00000004,
            0x00040015, 0x00000017, 0x00000020, 0x00000000, 0x0004002b, 0x00000017, 0x00000018, 0x00000001,
            0x0004001c, 0x00000019, 0x00000006, 0x00000018, 0x0006001e, 0x0000001a, 0x00000016, 0x00000006,
            0x00000019, 0x00000019, 0x00040020, 0x0000001b, 0x00000003, 0x0000001a, 0x0004003b, 0x0000001b,
            0x0000001c, 0x00000003, 0x0004002b, 0x0000000a, 0x0000001d, 0x00000000, 0x0004001e, 0x0000001e,
            0x00000016, 0x00000016, 0x00040020, 0x0000001f, 0x00000009, 0x0000001e, 0x0004003b, 0x0000001f,
            0x00000020, 0x00000009, 0x00040020, 0x00000021, 0x00000009, 0x00000016, 0x0004002b, 0x00000006,
            0x0000002a, 0x00000000, 0x0004002b, 0x00000006, 0x0000002b, 0x3f800000, 0x00040020, 0x0000002f,
            0x00000003, 0x00000016, 0x00040020, 0x00000031, 0x00000003, 0x00000007, 0x0004003b, 0x00000031,
            0x00000032, 0x00000003, 0x00050036, 0x00000002, 0x00000004, 0x00000000, 0x00000003, 0x000200f8,
            0x00000005, 0x0004003d, 0x0000000a, 0x0000000d, 0x0000000c, 0x000500c7, 0x0000000a, 0x0000000f,
            0x0000000d, 0x0000000e, 0x0004006f, 0x00000006, 0x00000010, 0x0000000f, 0x000500c3, 0x0000000a,
            0x00000012, 0x0000000d, 0x0000000e, 0x000500c7, 0x0000000a, 0x00000013, 0x00000012, 0x0000000e,
            0x0004006f, 0x00000006, 0x00000014, 0x00000013, 0x00050050, 0x00000007, 0x00000015, 0x00000010,
            0x00000014, 0x00050041, 0x00000021, 0x00000022, 0x00000020, 0x0000001d, 0x0004003d, 0x00000016,
            0x00000023, 0x00000022, 0x0007004f, 0x00000007, 0x00000024, 0x00000023, 0x00000023, 0x00000000,
            0x00000001, 0x0007004f, 0x00000007, 0x00000027, 0x00000023, 0x00000023, 0x00000002, 0x00000003,
            0x0008000c, 0x00000007, 0x00000029, 0x00000001, 0x0000002e, 0x00000024, 0x00000027, 0x00000015,
            0x00050051, 0x00000006, 0x0000002c, 0x00000029, 0x00000000, 0x00050051, 0x00000006, 0x0000002d,
            0x00000029, 0x00000001, 0x00070050, 0x00000016, 0x0000002e, 0x0000002c, 0x0000002d, 0x0000002a,
            0x0000002b, 0x00050041, 0x0000002f, 0x00000030, 0x0000001c, 0x0000001d, 0x0003003e, 0x00000030,
            0x0000002e, 0x00050041, 0x00000021, 0x00000033, 0x00000020, 0x0000000e, 0x0004003d, 0x00000016,
            0x00000034, 0x00000033, 0x0007004f, 0x00000007, 0x00000035, 0x00000034, 0x00000034, 0x00000000,
            0x00000001, 0x0007004f, 0x00000007, 0x00000038, 0x00000034, 0x00000034, 0x00000002, 0x00000003,
            0x0008000c, 0x00000007, 0x0000003a, 0x00000001, 0x0000002e, 0x00000035, 0x00000038, 0x00000015,
            0x0003003e, 0x00000032, 0x0000003a, 0x000100fd, 0x00010038
            ];
            let fragment: &[u32] = &[
            0x07230203, 0x00010600, 0x0008000b, 0x00000014, 0x00000000, 0x00020011, 0x00000001, 0x0006000b,
            0x00000001, 0x4c534c47, 0x6474732e, 0x3035342e, 0x00000000, 0x0003000e, 0x00000000, 0x00000001,
            0x0008000f, 0x00000004, 0x00000004, 0x6e69616d, 0x00000000, 0x00000009, 0x0000000d, 0x00000011,
            0x00030010, 0x00000004, 0x00000007, 0x00030003, 0x00000002, 0x000001c2, 0x00040005, 0x00000004,
            0x6e69616d, 0x00000000, 0x00040005, 0x00000009, 0x6f6c6f63, 0x00000072, 0x00030005, 0x0000000d,
            0x00786574, 0x00030005, 0x00000011, 0x00007675, 0x00040047, 0x00000009, 0x0000001e, 0x00000000,
            0x00040047, 0x0000000d, 0x00000021, 0x00000000, 0x00040047, 0x0000000d, 0x00000022, 0x00000000,
            0x00040047, 0x00000011, 0x0000001e, 0x00000000, 0x00020013, 0x00000002, 0x00030021, 0x00000003,
            0x00000002, 0x00030016, 0x00000006, 0x00000020, 0x00040017, 0x00000007, 0x00000006, 0x00000004,
            0x00040020, 0x00000008, 0x00000003, 0x00000007, 0x0004003b, 0x00000008, 0x00000009, 0x00000003,
            0x00090019, 0x0000000a, 0x00000006, 0x00000001, 0x00000000, 0x00000000, 0x00000000, 0x00000001,
            0x00000000, 0x0003001b, 0x0000000b, 0x0000000a, 0x00040020, 0x0000000c, 0x00000000, 0x0000000b,
            0x0004003b, 0x0000000c, 0x0000000d, 0x00000000, 0x00040017, 0x0000000f, 0x00000006, 0x00000002,
            0x00040020, 0x00000010, 0x00000001, 0x0000000f, 0x0004003b, 0x00000010, 0x00000011, 0x00000001,
            0x00050036, 0x00000002, 0x00000004, 0x00000000, 0x00000003, 0x000200f8, 0x00000005, 0x0004003d,
            0x0000000b, 0x0000000e, 0x0000000d, 0x0004003d, 0x0000000f, 0x00000012, 0x00000011, 0x00050057,
            0x00000007, 0x00000013, 0x0000000e, 0x00000012, 0x0003003e, 0x00000009, 0x00000013, 0x000100fd,
            0x00010038
            ];
            let vertex = gpu
                .device
                .create_shader_module(&vk::ShaderModuleCreateInfo::default().code(vertex), None)
                .unwrap();
            let fragment = gpu
                .device
                .create_shader_module(&vk::ShaderModuleCreateInfo::default().code(fragment), None)
                .unwrap();
            let stages = [
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::VERTEX)
                    .module(vertex)
                    .name(c"main"),
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::FRAGMENT)
                    .module(fragment)
                    .name(c"main"),
            ];
            let blend = [vk::PipelineColorBlendAttachmentState::default()
                .blend_enable(true)
                .src_color_blend_factor(vk::BlendFactor::ONE)
                .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
                .color_blend_op(vk::BlendOp::ADD)
                .src_alpha_blend_factor(vk::BlendFactor::ONE)
                .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
                .alpha_blend_op(vk::BlendOp::ADD)
                .color_write_mask(vk::ColorComponentFlags::RGBA)];
            let formats = [vk::Format::B8G8R8A8_UNORM];
            let mut rendering = vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&formats);
            gpu.pipeline = gpu
                .device
                .create_graphics_pipelines(
                    vk::PipelineCache::null(),
                    &[vk::GraphicsPipelineCreateInfo::default()
                        .stages(&stages)
                        .vertex_input_state(&vk::PipelineVertexInputStateCreateInfo::default())
                        .input_assembly_state(
                            &vk::PipelineInputAssemblyStateCreateInfo::default()
                                .topology(vk::PrimitiveTopology::TRIANGLE_STRIP),
                        )
                        .viewport_state(
                            &vk::PipelineViewportStateCreateInfo::default()
                                .viewport_count(1)
                                .scissor_count(1),
                        )
                        .rasterization_state(
                            &vk::PipelineRasterizationStateCreateInfo::default()
                                .polygon_mode(vk::PolygonMode::FILL)
                                .cull_mode(vk::CullModeFlags::NONE)
                                .line_width(1.0),
                        )
                        .multisample_state(
                            &vk::PipelineMultisampleStateCreateInfo::default()
                                .rasterization_samples(vk::SampleCountFlags::TYPE_1),
                        )
                        .color_blend_state(&vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend))
                        .dynamic_state(
                            &vk::PipelineDynamicStateCreateInfo::default()
                                .dynamic_states(&[vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR]),
                        )
                        .layout(gpu.layout)
                        .push_next(&mut rendering)],
                    None,
                )
                .unwrap()[0];
            gpu.device.destroy_shader_module(vertex, None);
            gpu.device.destroy_shader_module(fragment, None);
            gpu
        }
    }

    fn memory_type(&self, bits: u32, wanted: vk::MemoryPropertyFlags) -> u32 {
        (0..self.memory.memory_type_count)
            .find(|index| bits & (1 << index) != 0 && self.memory.memory_types[*index as usize].property_flags.contains(wanted))
            .or_else(|| {
                (0..self.memory.memory_type_count).find(|index| {
                    bits & (1 << index) != 0
                        && self.memory.memory_types[*index as usize]
                            .property_flags
                            .contains(wanted & !vk::MemoryPropertyFlags::HOST_CACHED)
                })
            })
            .unwrap()
    }

    fn image(
        &self,
        width: u32,
        height: u32,
        usage: vk::ImageUsageFlags,
        opaque: bool,
    ) -> (vk::Image, vk::DeviceMemory, vk::ImageView) {
        unsafe {
            let image = self
                .device
                .create_image(
                    &vk::ImageCreateInfo::default()
                        .image_type(vk::ImageType::TYPE_2D)
                        .format(vk::Format::B8G8R8A8_UNORM)
                        .extent(vk::Extent3D { width, height, depth: 1 })
                        .mip_levels(1)
                        .array_layers(1)
                        .samples(vk::SampleCountFlags::TYPE_1)
                        .tiling(vk::ImageTiling::OPTIMAL)
                        .usage(usage)
                        .initial_layout(vk::ImageLayout::UNDEFINED),
                    None,
                )
                .unwrap();
            let requirements = self.device.get_image_memory_requirements(image);
            let memory = self
                .device
                .allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(requirements.size)
                        .memory_type_index(
                            self.memory_type(requirements.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL),
                        ),
                    None,
                )
                .unwrap();
            self.device.bind_image_memory(image, memory, 0).unwrap();
            let view = self
                .device
                .create_image_view(
                    &vk::ImageViewCreateInfo::default()
                        .image(image)
                        .view_type(vk::ImageViewType::TYPE_2D)
                        .format(vk::Format::B8G8R8A8_UNORM)
                        .components(vk::ComponentMapping {
                            r: vk::ComponentSwizzle::IDENTITY,
                            g: vk::ComponentSwizzle::IDENTITY,
                            b: vk::ComponentSwizzle::IDENTITY,
                            a: if opaque { vk::ComponentSwizzle::ONE } else { vk::ComponentSwizzle::IDENTITY },
                        })
                        .subresource_range(SUBRESOURCE),
                    None,
                )
                .unwrap();
            (image, memory, view)
        }
    }

    fn buffer(
        &self,
        size: u64,
        usage: vk::BufferUsageFlags,
        wanted: vk::MemoryPropertyFlags,
    ) -> (vk::Buffer, vk::DeviceMemory, *mut u8) {
        unsafe {
            let buffer = self
                .device
                .create_buffer(&vk::BufferCreateInfo::default().size(size).usage(usage), None)
                .unwrap();
            let requirements = self.device.get_buffer_memory_requirements(buffer);
            let memory = self
                .device
                .allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(requirements.size)
                        .memory_type_index(self.memory_type(requirements.memory_type_bits, wanted)),
                    None,
                )
                .unwrap();
            self.device.bind_buffer_memory(buffer, memory, 0).unwrap();
            let pointer = self
                .device
                .map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
                .unwrap() as *mut u8;
            (buffer, memory, pointer)
        }
    }

    fn begin(&mut self) {
        self.textures.values_mut().for_each(|texture| texture.used = false);
        self.cursor = 0;
        self.uploads.clear();
        self.quads.clear();
    }

    fn current(&mut self, key: &Key, commit: &CommitCounter) -> bool {
        match self.textures.get_mut(key) {
            Some(texture) if texture.commit.as_ref() == Some(commit) => {
                texture.used = true;
                true
            }
            _ => false,
        }
    }

    fn upload(
        &mut self,
        key: &Key,
        commit: Option<CommitCounter>,
        width: u32,
        height: u32,
        stride: u32,
        opaque: bool,
        pixels: *const u8,
    ) {
        unsafe {
            let size = stride as u64 * height as u64;
            if self.cursor + size > STAGING {
                return;
            }
            let reusable = self
                .textures
                .get(key)
                .is_some_and(|texture| texture.width == width && texture.height == height && texture.opaque == opaque);
            if !reusable {
                if let Some(old) = self.textures.remove(key) {
                    self.destroy(old);
                }
                let (image, memory, view) = self.image(
                    width,
                    height,
                    vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
                    opaque,
                );
                let set = self
                    .device
                    .allocate_descriptor_sets(
                        &vk::DescriptorSetAllocateInfo::default()
                            .descriptor_pool(self.descriptors)
                            .set_layouts(&[self.set_layout]),
                    )
                    .unwrap()[0];
                self.device.update_descriptor_sets(
                    &[vk::WriteDescriptorSet::default()
                        .dst_set(set)
                        .dst_binding(0)
                        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                        .image_info(&[vk::DescriptorImageInfo {
                            sampler: self.sampler,
                            image_view: view,
                            image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                        }])],
                    &[],
                );
                self.textures.insert(
                    key.clone(),
                    Texture { image, memory, view, set, width, height, opaque, commit: None, used: true },
                );
            }
            std::ptr::copy_nonoverlapping(pixels, self.staging.2.add(self.cursor as usize), size as usize);
            let texture = self.textures.get_mut(key).unwrap();
            texture.commit = commit;
            texture.used = true;
            self.uploads.push((key.clone(), self.cursor, stride / 4));
            self.cursor += size.next_multiple_of(16);
        }
    }

    fn quad(&mut self, key: Key, x: f32, y: f32, width: f32, height: f32, source: [f32; 4]) {
        let (w, h) = (self.width as f32, self.height as f32);
        self.quads.push((
            key,
            [
                2.0 * x / w - 1.0,
                2.0 * y / h - 1.0,
                2.0 * (x + width) / w - 1.0,
                2.0 * (y + height) / h - 1.0,
                source[0],
                source[1],
                source[2],
                source[3],
            ],
        ));
    }

    fn render(&mut self) -> *const u8 {
        unsafe {
            let device = &self.device;
            let cmd = self.cmd;
            device.reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty()).unwrap();
            device
                .begin_command_buffer(
                    cmd,
                    &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .unwrap();
            self.textures.retain(|key, texture| {
                let keep = texture.used || *key == Key::White;
                if !keep {
                    device.free_descriptor_sets(self.descriptors, &[texture.set]).ok();
                    device.destroy_image_view(texture.view, None);
                    device.destroy_image(texture.image, None);
                    device.free_memory(texture.memory, None);
                }
                keep
            });
            for (key, offset, row) in &self.uploads {
                let texture = &self.textures[key];
                barrier(
                    device,
                    cmd,
                    texture.image,
                    vk::ImageLayout::UNDEFINED,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    (vk::PipelineStageFlags2::NONE, vk::AccessFlags2::NONE),
                    (vk::PipelineStageFlags2::COPY, vk::AccessFlags2::TRANSFER_WRITE),
                );
                device.cmd_copy_buffer_to_image(
                    cmd,
                    self.staging.0,
                    texture.image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[vk::BufferImageCopy::default()
                        .buffer_offset(*offset)
                        .buffer_row_length(*row)
                        .image_subresource(LAYERS)
                        .image_extent(vk::Extent3D { width: texture.width, height: texture.height, depth: 1 })],
                );
                barrier(
                    device,
                    cmd,
                    texture.image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    (vk::PipelineStageFlags2::COPY, vk::AccessFlags2::TRANSFER_WRITE),
                    (vk::PipelineStageFlags2::FRAGMENT_SHADER, vk::AccessFlags2::SHADER_SAMPLED_READ),
                );
            }
            barrier(
                device,
                cmd,
                self.target.0,
                vk::ImageLayout::UNDEFINED,
                vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                (vk::PipelineStageFlags2::NONE, vk::AccessFlags2::NONE),
                (
                    vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT,
                    vk::AccessFlags2::COLOR_ATTACHMENT_WRITE,
                ),
            );
            let area = vk::Rect2D { offset: vk::Offset2D { x: 0, y: 0 }, extent: vk::Extent2D { width: self.width, height: self.height } };
            device.cmd_begin_rendering(
                cmd,
                &vk::RenderingInfo::default()
                    .render_area(area)
                    .layer_count(1)
                    .color_attachments(&[vk::RenderingAttachmentInfo::default()
                        .image_view(self.target.2)
                        .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                        .load_op(vk::AttachmentLoadOp::CLEAR)
                        .store_op(vk::AttachmentStoreOp::STORE)
                        .clear_value(vk::ClearValue { color: vk::ClearColorValue { float32: BACKGROUND } })]),
            );
            device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, self.pipeline);
            device.cmd_set_viewport(
                cmd,
                0,
                &[vk::Viewport {
                    x: 0.0,
                    y: 0.0,
                    width: self.width as f32,
                    height: self.height as f32,
                    min_depth: 0.0,
                    max_depth: 1.0,
                }],
            );
            device.cmd_set_scissor(cmd, 0, &[area]);
            for (key, constants) in &self.quads {
                if let Some(texture) = self.textures.get(key) {
                    device.cmd_bind_descriptor_sets(
                        cmd,
                        vk::PipelineBindPoint::GRAPHICS,
                        self.layout,
                        0,
                        &[texture.set],
                        &[],
                    );
                    device.cmd_push_constants(
                        cmd,
                        self.layout,
                        vk::ShaderStageFlags::VERTEX,
                        0,
                        std::slice::from_raw_parts(constants.as_ptr() as *const u8, 32),
                    );
                    device.cmd_draw(cmd, 4, 1, 0, 0);
                }
            }
            device.cmd_end_rendering(cmd);
            barrier(
                device,
                cmd,
                self.target.0,
                vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                (
                    vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT,
                    vk::AccessFlags2::COLOR_ATTACHMENT_WRITE,
                ),
                (vk::PipelineStageFlags2::COPY, vk::AccessFlags2::TRANSFER_READ),
            );
            device.cmd_copy_image_to_buffer(
                cmd,
                self.target.0,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                self.readback.0,
                &[vk::BufferImageCopy::default()
                    .image_subresource(LAYERS)
                    .image_extent(vk::Extent3D { width: self.width, height: self.height, depth: 1 })],
            );
            device.end_command_buffer(cmd).unwrap();
            device
                .queue_submit2(
                    self.queue,
                    &[vk::SubmitInfo2::default()
                        .command_buffer_infos(&[vk::CommandBufferSubmitInfo::default().command_buffer(cmd)])],
                    self.fence,
                )
                .unwrap();
            device.wait_for_fences(&[self.fence], true, u64::MAX).unwrap();
            device.reset_fences(&[self.fence]).unwrap();
            self.readback.2
        }
    }

    fn destroy(&self, texture: Texture) {
        unsafe {
            self.device.free_descriptor_sets(self.descriptors, &[texture.set]).ok();
            self.device.destroy_image_view(texture.view, None);
            self.device.destroy_image(texture.image, None);
            self.device.free_memory(texture.memory, None);
        }
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        unsafe {
            self.device.device_wait_idle().ok();
            let textures = std::mem::take(&mut self.textures);
            textures.into_values().for_each(|texture| self.destroy(texture));
            self.device.destroy_pipeline(self.pipeline, None);
            self.device.destroy_pipeline_layout(self.layout, None);
            self.device.destroy_descriptor_pool(self.descriptors, None);
            self.device.destroy_descriptor_set_layout(self.set_layout, None);
            self.device.destroy_sampler(self.sampler, None);
            for (buffer, memory) in [(self.readback.0, self.readback.1), (self.staging.0, self.staging.1)] {
                self.device.destroy_buffer(buffer, None);
                self.device.free_memory(memory, None);
            }
            self.device.destroy_image_view(self.target.2, None);
            self.device.destroy_image(self.target.0, None);
            self.device.free_memory(self.target.1, None);
            self.device.destroy_fence(self.fence, None);
            self.device.destroy_command_pool(self.pool, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

const SUBRESOURCE: vk::ImageSubresourceRange = vk::ImageSubresourceRange {
    aspect_mask: vk::ImageAspectFlags::COLOR,
    base_mip_level: 0,
    level_count: 1,
    base_array_layer: 0,
    layer_count: 1,
};

const LAYERS: vk::ImageSubresourceLayers = vk::ImageSubresourceLayers {
    aspect_mask: vk::ImageAspectFlags::COLOR,
    mip_level: 0,
    base_array_layer: 0,
    layer_count: 1,
};

fn barrier(
    device: &ash::Device,
    cmd: vk::CommandBuffer,
    image: vk::Image,
    old: vk::ImageLayout,
    new: vk::ImageLayout,
    source: (vk::PipelineStageFlags2, vk::AccessFlags2),
    destination: (vk::PipelineStageFlags2, vk::AccessFlags2),
) {
    unsafe {
        device.cmd_pipeline_barrier2(
            cmd,
            &vk::DependencyInfo::default().image_memory_barriers(&[vk::ImageMemoryBarrier2::default()
                .src_stage_mask(source.0)
                .src_access_mask(source.1)
                .dst_stage_mask(destination.0)
                .dst_access_mask(destination.1)
                .old_layout(old)
                .new_layout(new)
                .image(image)
                .subresource_range(SUBRESOURCE)]),
        );
    }
}

struct Screen {
    crtc: crtc::Handle,
    connector: connector::Handle,
    mode: smithay::reexports::drm::control::Mode,
    buffers: [(DumbBuffer, framebuffer::Handle); 2],
    back: usize,
    flipping: bool,
    dirty: bool,
    modeset: bool,
    width: u32,
    height: u32,
}

struct State {
    start: Instant,
    display_handle: DisplayHandle,
    space: Space<Window>,
    signal: LoopSignal,
    compositor_state: CompositorState,
    xdg_shell_state: XdgShellState,
    shm_state: ShmState,
    _output_manager_state: OutputManagerState,
    seat_state: SeatState<State>,
    seat: Seat<State>,
    session: LibSeatSession,
    device: DrmDeviceFd,
    gpu: Gpu,
    screen: Screen,
    output: Output,
    active: bool,
}

impl State {
    fn new(event_loop: &mut EventLoop<'static, State>, display: Display<State>) -> State {
        let handle = event_loop.handle();
        let dh = display.handle();

        let (mut session, notifier) = LibSeatSession::new().unwrap();
        let seat_name = session.seat();
        let path = std::env::var_os("COMPOSITOR_DRM_DEVICE")
            .filter(|path| !path.is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| primary_gpu(&seat_name).ok().flatten())
            .or_else(|| all_gpus(&seat_name).ok().and_then(|gpus| gpus.into_iter().next()))
            .unwrap();
        let device = DrmDeviceFd::new(DeviceFd::from(
            session
                .open(&path, OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK)
                .unwrap(),
        ));

        let resources = device.resource_handles().unwrap();
        let mut taken = Vec::<crtc::Handle>::new();
        let (info, crtc) = resources
            .connectors()
            .iter()
            .filter_map(|handle| device.get_connector(*handle, true).ok())
            .filter(|info| info.state() == connector::State::Connected && !info.modes().is_empty())
            .find_map(|info| {
                let crtc = info
                    .encoders()
                    .iter()
                    .filter_map(|encoder| device.get_encoder(*encoder).ok())
                    .flat_map(|encoder| resources.filter_crtcs(encoder.possible_crtcs()))
                    .find(|crtc| !taken.contains(crtc))?;
                taken.push(crtc);
                Some((info, crtc))
            })
            .unwrap();
        let mode = info.modes()[info
            .modes()
            .iter()
            .position(|mode| mode.mode_type().contains(ModeTypeFlags::PREFERRED))
            .unwrap_or(0)];
        let (width, height) = (mode.size().0 as u32, mode.size().1 as u32);
        let buffers = [(); 2].map(|()| {
            let buffer = device.create_dumb_buffer((width, height), DrmFourcc::Xrgb8888, 32).unwrap();
            let framebuffer = device.add_framebuffer(&buffer, 24, 32).unwrap();
            (buffer, framebuffer)
        });

        let output_mode = OutputMode::from(mode);
        let output = Output::new(
            format!("{}-{}", info.interface().as_str(), info.interface_id()),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: info.subpixel().into(),
                make: "Unknown".into(),
                model: "Unknown".into(),
                serial_number: "Unknown".into(),
            },
        );
        output.create_global::<State>(&dh);
        output.set_preferred(output_mode);
        output.change_current_state(Some(output_mode), None, None, Some((0, 0).into()));
        let mut space = Space::default();
        space.map_output(&output, (0, 0));

        let mut seat_state = SeatState::new();
        let mut seat: Seat<State> = seat_state.new_wl_seat(&dh, "seat0");
        seat.add_keyboard(Default::default(), 200, 25).unwrap();
        seat.add_pointer();

        let socket = ListeningSocketSource::new_auto().unwrap();
        handle
            .insert_source(socket, |stream, _, state| {
                state
                    .display_handle
                    .insert_client(stream, Arc::new(ClientRecord::default()))
                    .unwrap();
            })
            .unwrap();
        handle
            .insert_source(Generic::new(display, Interest::READ, Mode::Level), |_, display, state| {
                unsafe { display.get_mut().dispatch_clients(state).unwrap() };
                Ok(PostAction::Continue)
            })
            .unwrap();
        handle
            .insert_source(
                Generic::new(device.clone(), Interest::READ, Mode::Level),
                |_, _, state| {
                    let flips = state
                        .device
                        .receive_events()
                        .unwrap()
                        .filter(|event| matches!(event, DrmEvent::PageFlip(_)))
                        .count();
                    if flips > 0 {
                        state.screen.flipping = false;
                        state.frame_done();
                    }
                    Ok(PostAction::Continue)
                },
            )
            .unwrap();

        let mut input = Libinput::new_with_udev::<LibinputSessionInterface<LibSeatSession>>(session.clone().into());
        input.udev_assign_seat(&seat_name).unwrap();
        handle
            .insert_source(LibinputInputBackend::new(input.clone()), |event, _, state| {
                state.process_input_event(event);
            })
            .unwrap();
        handle
            .insert_source(notifier, move |event, _, state| match event {
                SessionEvent::PauseSession => {
                    input.suspend();
                    state.active = false;
                }
                SessionEvent::ActivateSession => {
                    input.resume().ok();
                    state.active = true;
                    state.screen.modeset = true;
                    state.screen.flipping = false;
                    state.present();
                }
            })
            .unwrap();
        handle.insert_idle(|state| state.present());

        State {
            start: Instant::now(),
            display_handle: dh.clone(),
            space,
            signal: event_loop.get_signal(),
            compositor_state: CompositorState::new::<State>(&dh),
            xdg_shell_state: XdgShellState::new::<State>(&dh),
            shm_state: ShmState::new::<State>(&dh, vec![]),
            _output_manager_state: OutputManagerState::new_with_xdg_output::<State>(&dh),
            seat_state,
            seat,
            session,
            device,
            gpu: Gpu::new(width, height),
            screen: Screen {
                crtc,
                connector: info.handle(),
                mode,
                buffers,
                back: 0,
                flipping: false,
                dirty: false,
                modeset: true,
                width,
                height,
            },
            output,
            active: true,
        }
    }

    fn queue_present(&mut self) {
        match self.screen.flipping {
            true => self.screen.dirty = true,
            false => self.present(),
        }
    }

    fn present(&mut self) {
        if !self.active || self.screen.flipping {
            return;
        }
        self.screen.dirty = false;
        let State { gpu, space, seat, screen, device, .. } = self;
        gpu.begin();
        if !gpu.textures.contains_key(&Key::White) {
            gpu.upload(&Key::White, None, 1, 1, 4, true, [0xffu8; 4].as_ptr());
        }
        space.elements().for_each(|window| {
            let location = space.element_location(window).unwrap() - window.geometry().loc;
            with_surface_tree_downward(
                window.toplevel().unwrap().wl_surface(),
                location,
                |_, states, origin| match states.data_map.get::<RendererSurfaceStateUserData>() {
                    Some(data) => match data.lock().unwrap().view() {
                        Some(view) => TraversalAction::DoChildren(*origin + view.offset),
                        None => TraversalAction::SkipChildren,
                    },
                    None => TraversalAction::SkipChildren,
                },
                |surface, states, origin| {
                    let Some(data) = states.data_map.get::<RendererSurfaceStateUserData>() else { return };
                    let data = data.lock().unwrap();
                    let (Some(view), Some(buffer), Some(size)) = (data.view(), data.buffer(), data.buffer_size()) else {
                        return;
                    };
                    let key = Key::Surface(surface.id());
                    if !gpu.current(&key, &data.current_commit()) {
                        with_buffer_contents(buffer, |pixels, length, shm: BufferData| {
                            let format = shm.format;
                            let end = shm.offset as i64 + shm.stride as i64 * shm.height as i64;
                            if (format == wl_shm::Format::Argb8888 || format == wl_shm::Format::Xrgb8888)
                                && shm.offset >= 0
                                && shm.stride >= shm.width * 4
                                && end <= length as i64
                            {
                                gpu.upload(
                                    &key,
                                    Some(data.current_commit()),
                                    shm.width as u32,
                                    shm.height as u32,
                                    shm.stride as u32,
                                    format == wl_shm::Format::Xrgb8888,
                                    pixels.wrapping_add(shm.offset as usize),
                                );
                            }
                        })
                        .ok();
                    }
                    let (width, height) = (size.w as f32, size.h as f32);
                    gpu.quad(
                        key,
                        origin.x as f32,
                        origin.y as f32,
                        view.dst.w as f32,
                        view.dst.h as f32,
                        [
                            view.src.loc.x as f32 / width,
                            view.src.loc.y as f32 / height,
                            (view.src.loc.x + view.src.size.w) as f32 / width,
                            (view.src.loc.y + view.src.size.h) as f32 / height,
                        ],
                    );
                },
                |_, _, _| true,
            );
        });
        let pointer = seat.get_pointer().unwrap().current_location();
        gpu.quad(Key::White, pointer.x as f32, pointer.y as f32, 10.0, 10.0, [0.0, 0.0, 1.0, 1.0]);

        let pixels = gpu.render();
        let (buffer, framebuffer) = &mut screen.buffers[screen.back];
        let pitch = buffer.pitch() as usize;
        let row = screen.width as usize * 4;
        let mut mapping = device.map_dumb_buffer(buffer).unwrap();
        for y in 0..screen.height as usize {
            unsafe {
                std::ptr::copy_nonoverlapping(pixels.add(y * row), mapping.as_mut()[y * pitch..].as_mut_ptr(), row);
            }
        }
        drop(mapping);
        let framebuffer = *framebuffer;
        match screen.modeset {
            true => {
                device
                    .set_crtc(screen.crtc, Some(framebuffer), (0, 0), &[screen.connector], Some(screen.mode))
                    .unwrap();
                screen.modeset = false;
                screen.back = 1 - screen.back;
                self.frame_done();
            }
            false => {
                device.page_flip(screen.crtc, framebuffer, PageFlipFlags::EVENT, None).unwrap();
                screen.flipping = true;
                screen.back = 1 - screen.back;
            }
        }
    }

    fn frame_done(&mut self) {
        let elapsed = self.start.elapsed();
        self.space.elements().for_each(|window| {
            window.send_frame(&self.output, elapsed, Some(Duration::ZERO), |_, _| Some(self.output.clone()))
        });
        if self.screen.dirty {
            self.present();
        }
    }

    fn surface_under(&self, position: Point<f64, Logical>) -> Option<(WlSurface, Point<f64, Logical>)> {
        self.space.element_under(position).and_then(|(window, location)| {
            window
                .surface_under(position - location.to_f64(), WindowSurfaceType::ALL)
                .map(|(surface, offset)| (surface, (offset + location).to_f64()))
        })
    }

    fn move_pointer(&mut self, position: Point<f64, Logical>, time: InputTime) {
        let pointer = self.seat.get_pointer().unwrap();
        let under = self.surface_under(position);
        pointer.motion(
            self,
            under,
            &MotionEvent { location: position, serial: SERIAL_COUNTER.next_serial(), time },
        );
        pointer.frame(self);
        self.queue_present();
    }

    fn process_input_event<I: InputBackend>(&mut self, event: InputEvent<I>) {
        match event {
            InputEvent::Keyboard { event } => {
                let pressed = event.state() == KeyState::Pressed;
                self.seat.get_keyboard().unwrap().input::<(), _>(
                    self,
                    event.key_code(),
                    event.state(),
                    SERIAL_COUNTER.next_serial(),
                    event.time(),
                    move |state, modifiers, handle| {
                        let symbol = handle.modified_sym().raw();
                        let first = Keysym::XF86_Switch_VT_1.raw();
                        if pressed && modifiers.ctrl && modifiers.alt && symbol == Keysym::BackSpace.raw() {
                            state.signal.stop();
                            FilterResult::Intercept(())
                        } else if pressed && (first..first + 12).contains(&symbol) {
                            state.session.change_vt((symbol - first + 1) as i32).ok();
                            FilterResult::Intercept(())
                        } else {
                            FilterResult::Forward
                        }
                    },
                );
            }
            InputEvent::PointerMotion { event } => {
                let current = self.seat.get_pointer().unwrap().current_location();
                let position = Point::<f64, Logical>::from((
                    (current.x + event.delta_x()).clamp(0.0, self.screen.width as f64 - 1.0),
                    (current.y + event.delta_y()).clamp(0.0, self.screen.height as f64 - 1.0),
                ));
                self.move_pointer(position, event.time());
            }
            InputEvent::PointerMotionAbsolute { event } => {
                let position = event.position_transformed((self.screen.width as i32, self.screen.height as i32).into());
                self.move_pointer(position, event.time());
            }
            InputEvent::PointerButton { event } => {
                let pointer = self.seat.get_pointer().unwrap();
                let keyboard = self.seat.get_keyboard().unwrap();
                let serial = SERIAL_COUNTER.next_serial();
                let button_state = event.state();
                if button_state == ButtonState::Pressed && !pointer.is_grabbed() {
                    match self.space.element_under(pointer.current_location()).map(|(window, _)| window.clone()) {
                        Some(window) => {
                            self.space.raise_element(&window, true);
                            keyboard.set_focus(self, Some(window.toplevel().unwrap().wl_surface().clone()), serial);
                            self.space
                                .elements()
                                .for_each(|window| {
                                    window.toplevel().unwrap().send_pending_configure();
                                });
                        }
                        None => {
                            self.space.elements().for_each(|window| {
                                window.set_activated(false);
                                window.toplevel().unwrap().send_pending_configure();
                            });
                            keyboard.set_focus(self, Option::<WlSurface>::None, serial);
                        }
                    }
                }
                pointer.button(
                    self,
                    &ButtonEvent { button: event.button_code(), state: button_state, serial, time: event.time() },
                );
                pointer.frame(self);
                self.queue_present();
            }
            InputEvent::PointerAxis { event } => {
                let mut frame = AxisFrame::new(event.time()).source(event.source());
                for axis in [Axis::Horizontal, Axis::Vertical] {
                    let amount = event
                        .amount(axis)
                        .unwrap_or_else(|| event.amount_v120(axis).unwrap_or(0.0) * 15.0 / 120.0);
                    if amount != 0.0 {
                        frame = frame.value(axis, amount);
                        if let Some(discrete) = event.amount_v120(axis) {
                            frame = frame.v120(axis, discrete as i32);
                        }
                    } else if event.source() == AxisSource::Finger {
                        frame = frame.stop(axis);
                    }
                }
                let pointer = self.seat.get_pointer().unwrap();
                pointer.axis(self, frame);
                pointer.frame(self);
            }
            _ => {}
        }
    }
}

#[derive(Default)]
struct ClientRecord {
    compositor_state: CompositorClientState,
}

impl ClientData for ClientRecord {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
}

impl CompositorHandler for State {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client.get_data::<ClientRecord>().unwrap().compositor_state
    }

    fn commit(&mut self, surface: &WlSurface) {
        on_commit_buffer_handler::<Self>(surface);
        if let Some(window) = self
            .space
            .elements()
            .find(|window| window.toplevel().unwrap().wl_surface() == surface)
        {
            window.on_commit();
            let configured = with_states(surface, |states| {
                states
                    .data_map
                    .get::<XdgToplevelSurfaceData>()
                    .unwrap()
                    .lock()
                    .unwrap()
                    .initial_configure_sent
            });
            if !configured {
                window.toplevel().unwrap().send_configure();
            }
        }
        self.queue_present();
    }
}

impl BufferHandler for State {
    fn buffer_destroyed(&mut self, _buffer: &wl_buffer::WlBuffer) {}
}

impl ShmHandler for State {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

impl SeatHandler for State {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<State> {
        &mut self.seat_state
    }
}

impl OutputHandler for State {}

impl PointerConstraintsHandler for State {}

impl XdgShellHandler for State {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        let offset = 40 * (self.space.elements().count() as i32 + 1);
        let wl_surface = surface.wl_surface().clone();
        self.space.map_element(Window::new_wayland_window(surface), (offset, offset), true);
        self.seat
            .get_keyboard()
            .unwrap()
            .set_focus(self, Some(wl_surface), SERIAL_COUNTER.next_serial());
    }

    fn new_popup(&mut self, _surface: PopupSurface, _positioner: PositionerState) {}

    fn grab(&mut self, _surface: PopupSurface, _seat: wl_seat::WlSeat, _serial: Serial) {}

    fn reposition_request(&mut self, _surface: PopupSurface, _positioner: PositionerState, _token: u32) {}
}

smithay::delegate_dispatch2!(State);

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(frame: *const u8, width: u32, x: u32, y: u32) -> [u8; 4] {
        unsafe { *(frame.add(((y * width + x) * 4) as usize) as *const [u8; 4]) }
    }

    fn close(actual: [u8; 4], expected: [u8; 4]) -> bool {
        actual.iter().zip(expected).all(|(a, e)| (*a as i32 - e as i32).abs() <= 2)
    }

    #[test]
    fn background_quads_and_blending() {
        let mut gpu = Gpu::new(64, 48);
        gpu.begin();
        let opaque: [u8; 8] = [0, 0, 255, 255, 0, 255, 0, 255];
        let translucent: [u8; 4] = [0, 0, 128, 128];
        gpu.upload(&Key::Test(1), None, 2, 1, 8, true, opaque.as_ptr());
        gpu.upload(&Key::Test(2), None, 1, 1, 4, false, translucent.as_ptr());
        gpu.quad(Key::Test(1), 8.0, 8.0, 16.0, 8.0, [0.0, 0.0, 1.0, 1.0]);
        gpu.quad(Key::Test(2), 40.0, 8.0, 8.0, 8.0, [0.0, 0.0, 1.0, 1.0]);
        let frame = gpu.render();
        assert!(close(pixel(frame, 64, 0, 0), [56, 56, 56, 255]));
        assert!(close(pixel(frame, 64, 63, 47), [56, 56, 56, 255]));
        assert!(close(pixel(frame, 64, 10, 12), [0, 0, 255, 255]));
        assert!(close(pixel(frame, 64, 22, 12), [0, 255, 0, 255]));
        assert!(close(pixel(frame, 64, 44, 12), [28, 28, 156, 255]));
        assert!(close(pixel(frame, 64, 30, 12), [56, 56, 56, 255]));
        gpu.begin();
        let frame = gpu.render();
        assert!(close(pixel(frame, 64, 10, 12), [56, 56, 56, 255]));
    }

    #[test]
    fn texture_reuse_and_resize() {
        let mut gpu = Gpu::new(32, 32);
        let big = [0x80u8; 16 * 16 * 4];
        for size in [4u32, 16, 4] {
            gpu.begin();
            gpu.upload(&Key::Test(7), None, size, size, size * 4, true, big.as_ptr());
            gpu.quad(Key::Test(7), 0.0, 0.0, 32.0, 32.0, [0.0, 0.0, 1.0, 1.0]);
            let frame = gpu.render();
            assert!(close(pixel(frame, 32, 16, 16), [128, 128, 128, 255]));
        }
        assert_eq!(gpu.textures.len(), 1);
    }

    fn solid(gpu: &mut Gpu, id: u32, bgra: [u8; 4]) {
        gpu.upload(&Key::Test(id), None, 1, 1, 4, true, bgra.as_ptr());
    }

    #[test]
    fn stride_rows_and_one_to_one_mapping() {
        let mut gpu = Gpu::new(32, 16);
        let red = [0u8, 0, 255, 255];
        let green = [0u8, 255, 0, 255];
        let blue = [255u8, 0, 0, 255];
        let white = [255u8; 4];
        let mut data = [0xAAu8; 64];
        [red, green, blue, white]
            .iter()
            .enumerate()
            .for_each(|(i, color)| data[i * 4..i * 4 + 4].copy_from_slice(color));
        [white, blue, green, red]
            .iter()
            .enumerate()
            .for_each(|(i, color)| data[32 + i * 4..32 + i * 4 + 4].copy_from_slice(color));
        gpu.begin();
        gpu.upload(&Key::Test(1), None, 4, 2, 32, true, data.as_ptr());
        gpu.quad(Key::Test(1), 10.0, 5.0, 4.0, 2.0, [0.0, 0.0, 1.0, 1.0]);
        let frame = gpu.render();
        [red, green, blue, white]
            .iter()
            .enumerate()
            .for_each(|(i, color)| assert!(close(pixel(frame, 32, 10 + i as u32, 5), *color)));
        [white, blue, green, red]
            .iter()
            .enumerate()
            .for_each(|(i, color)| assert!(close(pixel(frame, 32, 10 + i as u32, 6), *color)));
        assert!(close(pixel(frame, 32, 14, 5), [56, 56, 56, 255]));
        assert!(close(pixel(frame, 32, 9, 6), [56, 56, 56, 255]));
        assert!(close(pixel(frame, 32, 10, 7), [56, 56, 56, 255]));
    }

    #[test]
    fn source_rectangle_selects_sub_image() {
        let mut gpu = Gpu::new(16, 8);
        let mut data = [0u8; 32];
        (0..8).for_each(|i| data[i * 4..i * 4 + 4].copy_from_slice(&[i as u8 * 32, i as u8 * 32, i as u8 * 32, 255]));
        gpu.begin();
        gpu.upload(&Key::Test(1), None, 8, 1, 32, true, data.as_ptr());
        gpu.quad(Key::Test(1), 2.0, 2.0, 4.0, 1.0, [0.5, 0.0, 1.0, 1.0]);
        gpu.quad(Key::Test(1), 2.0, 4.0, 4.0, 1.0, [0.0, 0.0, 0.5, 1.0]);
        let frame = gpu.render();
        (0..4).for_each(|i| {
            let right = (4 + i) as u8 * 32;
            let left = i as u8 * 32;
            assert!(close(pixel(frame, 16, 2 + i, 2), [right, right, right, 255]));
            assert!(close(pixel(frame, 16, 2 + i, 4), [left, left, left, 255]));
        });
    }

    #[test]
    fn z_order_and_offscreen_clipping() {
        let mut gpu = Gpu::new(32, 32);
        gpu.begin();
        solid(&mut gpu, 1, [0, 0, 255, 255]);
        solid(&mut gpu, 2, [0, 255, 0, 255]);
        gpu.quad(Key::Test(1), 4.0, 4.0, 16.0, 16.0, [0.0, 0.0, 1.0, 1.0]);
        gpu.quad(Key::Test(2), 12.0, 12.0, 16.0, 16.0, [0.0, 0.0, 1.0, 1.0]);
        gpu.quad(Key::Test(1), -8.0, -8.0, 16.0, 16.0, [0.0, 0.0, 1.0, 1.0]);
        gpu.quad(Key::Test(2), 28.0, 0.0, 16.0, 4.0, [0.0, 0.0, 1.0, 1.0]);
        let frame = gpu.render();
        assert!(close(pixel(frame, 32, 6, 14), [0, 0, 255, 255]));
        assert!(close(pixel(frame, 32, 14, 14), [0, 255, 0, 255]));
        assert!(close(pixel(frame, 32, 26, 26), [0, 255, 0, 255]));
        assert!(close(pixel(frame, 32, 28, 4), [56, 56, 56, 255]));
        assert!(close(pixel(frame, 32, 0, 0), [0, 0, 255, 255]));
        assert!(close(pixel(frame, 32, 7, 7), [0, 0, 255, 255]));
        assert!(close(pixel(frame, 32, 31, 0), [0, 255, 0, 255]));
        assert!(close(pixel(frame, 32, 31, 3), [0, 255, 0, 255]));
        assert!(close(pixel(frame, 32, 31, 4), [56, 56, 56, 255]));
    }

    #[test]
    fn commit_counter_skips_reupload_and_detects_change() {
        let mut gpu = Gpu::new(8, 8);
        let mut commit = CommitCounter::default();
        gpu.begin();
        assert!(!gpu.current(&Key::Test(1), &commit));
        gpu.upload(&Key::Test(1), Some(commit), 1, 1, 4, true, [0, 0, 255, 255].as_ptr());
        gpu.quad(Key::Test(1), 0.0, 0.0, 8.0, 8.0, [0.0, 0.0, 1.0, 1.0]);
        assert!(close(pixel(gpu.render(), 8, 4, 4), [0, 0, 255, 255]));
        gpu.begin();
        assert!(gpu.current(&Key::Test(1), &commit));
        gpu.quad(Key::Test(1), 0.0, 0.0, 8.0, 8.0, [0.0, 0.0, 1.0, 1.0]);
        assert!(close(pixel(gpu.render(), 8, 4, 4), [0, 0, 255, 255]));
        commit.increment();
        gpu.begin();
        assert!(!gpu.current(&Key::Test(1), &commit));
        gpu.upload(&Key::Test(1), Some(commit), 1, 1, 4, true, [0, 255, 0, 255].as_ptr());
        gpu.quad(Key::Test(1), 0.0, 0.0, 8.0, 8.0, [0.0, 0.0, 1.0, 1.0]);
        assert!(close(pixel(gpu.render(), 8, 4, 4), [0, 255, 0, 255]));
    }

    #[test]
    fn many_textures_over_many_frames_and_cleanup() {
        let mut gpu = Gpu::new(320, 240);
        let color = |k: u32| [(k * 3 % 256) as u8, (k * 7 % 256) as u8, (k * 13 % 256) as u8, 255u8];
        for frame_index in 0..20u32 {
            gpu.begin();
            for k in 0..300u32 {
                let mut tile = [0u8; 16 * 16 * 4];
                tile.chunks_exact_mut(4).for_each(|px| px.copy_from_slice(&color(k + frame_index)));
                gpu.upload(&Key::Test(k), None, 16, 16, 64, true, tile.as_ptr());
                gpu.quad(Key::Test(k), (k % 20 * 16) as f32, (k / 20 * 16) as f32, 16.0, 16.0, [0.0, 0.0, 1.0, 1.0]);
            }
            let frame = gpu.render();
            for k in 0..300u32 {
                assert!(close(pixel(frame, 320, k % 20 * 16 + 8, k / 20 * 16 + 8), color(k + frame_index)));
            }
            assert_eq!(gpu.textures.len(), 300);
        }
        gpu.begin();
        let frame = gpu.render();
        assert!(close(pixel(frame, 320, 8, 8), [56, 56, 56, 255]));
        assert_eq!(gpu.textures.len(), 0);
    }

    #[test]
    fn oversized_upload_is_rejected_without_crash() {
        let mut gpu = Gpu::new(8, 8);
        gpu.begin();
        gpu.upload(&Key::Test(1), None, 4097, 4096, 4097 * 4, true, std::ptr::null());
        gpu.quad(Key::Test(1), 0.0, 0.0, 8.0, 8.0, [0.0, 0.0, 1.0, 1.0]);
        assert!(close(pixel(gpu.render(), 8, 4, 4), [56, 56, 56, 255]));
        assert_eq!(gpu.textures.len(), 0);
    }
}

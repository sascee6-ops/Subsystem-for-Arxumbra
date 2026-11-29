use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use ash::{
    ext::external_memory_host,
    vk::{self, TaggedStructure as _},
};
use smithay::{
    backend::{
        drm::DrmDeviceFd,
        input::{
            AbsolutePositionEvent, Axis, AxisSource, ButtonState, Event, InputBackend, InputEvent, InputTime,
            KeyState, KeyboardKeyEvent, PointerAxisEvent, PointerButtonEvent, PointerMotionEvent,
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
                framebuffer,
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
        pointer_constraints::PointerConstraintsHandler,
        shell::xdg::{
            PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState, XdgToplevelSurfaceData,
        },
        shm::{ShmHandler, ShmState, with_buffer_contents},
        socket::ListeningSocketSource,
    },
};

const BACKGROUND: [f32; 4] = [0.22, 0.22, 0.22, 1.0];
const PAGE: u64 = 16 << 20;

pub struct Compositor;

impl crate::Extension for Compositor {
    fn Start(self) {
        let mut event_loop: EventLoop<'static, State> = EventLoop::try_new().unwrap();
        let mut state = State::new(&mut event_loop, Display::new().unwrap());
        event_loop
            .run(None, &mut state, |state| {
                state.space.refresh();
                state.display_handle.flush_clients().unwrap();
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
    fresh: bool,
}

struct Page {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    pointer: *mut u8,
    size: u64,
}

struct Gpu {
    _entry: ash::Entry,
    instance: ash::Instance,
    device: ash::Device,
    host: external_memory_host::Device,
    queue: vk::Queue,
    memory: vk::PhysicalDeviceMemoryProperties,
    pool: vk::CommandPool,
    cmd: vk::CommandBuffer,
    fence: vk::Fence,
    width: u32,
    height: u32,
    target: (vk::Image, vk::DeviceMemory, vk::ImageView),
    pages: Vec<Page>,
    page: usize,
    cursor: u64,
    imports: Vec<(vk::Buffer, vk::DeviceMemory)>,
    set_layout: vk::DescriptorSetLayout,
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    descriptors: vk::DescriptorPool,
    sampler: vk::Sampler,
    textures: HashMap<Key, Texture>,
    copies: Vec<vk::BufferImageCopy>,
    uploads: Vec<(Key, usize, usize)>,
    quads: Vec<(Key, [f32; 8])>,
}

impl Gpu {
    fn new(width: u32, height: u32) -> Gpu {
        unsafe {
            let entry = ash::Entry::load().unwrap();
            let instance = entry
                .create_instance(
                    &vk::InstanceCreateInfo::default()
                        .application_info(&vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3)),
                    None,
                )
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
            let device = instance
                .create_device(
                    physical,
                    &vk::DeviceCreateInfo::default()
                        .queue_create_infos(&[vk::DeviceQueueCreateInfo::default()
                            .queue_family_index(family)
                            .queue_priorities(&[1.0])])
                        .enabled_extension_names(&[external_memory_host::NAME.as_ptr()])
                        .push(
                            &mut vk::PhysicalDeviceVulkan13Features::default()
                                .dynamic_rendering(true)
                                .synchronization2(true),
                        ),
                    None,
                )
                .unwrap();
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
            let set_layout = device
                .create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&[vk::DescriptorSetLayoutBinding::default()
                        .binding(0)
                        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                        .descriptor_count(1)
                        .stage_flags(vk::ShaderStageFlags::FRAGMENT)]),
                    None,
                )
                .unwrap();
            let layout = device
                .create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default()
                        .set_layouts(&[set_layout])
                        .push_constant_ranges(&[vk::PushConstantRange {
                            stage_flags: vk::ShaderStageFlags::VERTEX,
                            offset: 0,
                            size: 32,
                        }]),
                    None,
                )
                .unwrap();
            let vertex = device
                .create_shader_module(
                    &vk::ShaderModuleCreateInfo::default().code(&[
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
            
                    ]),
                    None,
                )
                .unwrap();
            let fragment = device
                .create_shader_module(
                    &vk::ShaderModuleCreateInfo::default().code(&[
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
            
                    ]),
                    None,
                )
                .unwrap();
            let pipeline = device
                .create_graphics_pipelines(
                    vk::PipelineCache::null(),
                    &[vk::GraphicsPipelineCreateInfo::default()
                        .stages(&[
                            vk::PipelineShaderStageCreateInfo::default()
                                .stage(vk::ShaderStageFlags::VERTEX)
                                .module(vertex)
                                .name(c"main"),
                            vk::PipelineShaderStageCreateInfo::default()
                                .stage(vk::ShaderStageFlags::FRAGMENT)
                                .module(fragment)
                                .name(c"main"),
                        ])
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
                        .color_blend_state(&vk::PipelineColorBlendStateCreateInfo::default().attachments(&[
                            vk::PipelineColorBlendAttachmentState::default()
                                .blend_enable(true)
                                .src_color_blend_factor(vk::BlendFactor::ONE)
                                .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
                                .color_blend_op(vk::BlendOp::ADD)
                                .src_alpha_blend_factor(vk::BlendFactor::ONE)
                                .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
                                .alpha_blend_op(vk::BlendOp::ADD)
                                .color_write_mask(vk::ColorComponentFlags::RGBA),
                        ]))
                        .dynamic_state(
                            &vk::PipelineDynamicStateCreateInfo::default()
                                .dynamic_states(&[vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR]),
                        )
                        .layout(layout)
                        .push(
                            &mut vk::PipelineRenderingCreateInfo::default()
                                .color_attachment_formats(&[vk::Format::B8G8R8A8_UNORM]),
                        )],
                    None,
                )
                .unwrap()[0];
            device.destroy_shader_module(vertex, None);
            device.destroy_shader_module(fragment, None);
            let sampler = device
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
            let descriptors = device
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
            let mut gpu = Gpu {
                _entry: entry,
                host: external_memory_host::Device::load(&instance, &device),
                queue: device.get_device_queue(family, 0),
                memory: instance.get_physical_device_memory_properties(physical),
                fence: device.create_fence(&vk::FenceCreateInfo::default(), None).unwrap(),
                instance,
                device,
                pool,
                cmd,
                width,
                height,
                target: Default::default(),
                pages: Vec::new(),
                page: 0,
                cursor: 0,
                imports: Vec::new(),
                set_layout,
                layout,
                pipeline,
                descriptors,
                sampler,
                textures: HashMap::new(),
                copies: Vec::new(),
                uploads: Vec::new(),
                quads: Vec::new(),
            };
            gpu.target = gpu.image(
                width,
                height,
                vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC,
                true,
            );
            gpu
        }
    }

    fn memory_type(&self, bits: u32, wanted: vk::MemoryPropertyFlags) -> u32 {
        let find = |wanted: vk::MemoryPropertyFlags| {
            (0..self.memory.memory_type_count).find(|index| {
                bits & (1 << index) != 0 && self.memory.memory_types[*index as usize].property_flags.contains(wanted)
            })
        };
        find(wanted)
            .or_else(|| find(wanted & !vk::MemoryPropertyFlags::HOST_CACHED))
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
            let memory = self
                .device
                .allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(self.device.get_buffer_memory_requirements(buffer).size)
                        .memory_type_index(
                            self.memory_type(self.device.get_buffer_memory_requirements(buffer).memory_type_bits, wanted),
                        ),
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

    fn import(&mut self, pointer: *mut u8, size: u64) -> vk::Buffer {
        unsafe {
            let buffer = self
                .device
                .create_buffer(
                    &vk::BufferCreateInfo::default()
                        .size(size)
                        .usage(vk::BufferUsageFlags::TRANSFER_DST)
                        .push(
                            &mut vk::ExternalMemoryBufferCreateInfo::default()
                                .handle_types(vk::ExternalMemoryHandleTypeFlags::HOST_ALLOCATION_EXT),
                        ),
                    None,
                )
                .unwrap();
            let mut properties = vk::MemoryHostPointerPropertiesEXT::default();
            (self.host.fp().get_memory_host_pointer_properties_ext)(
                self.host.device(),
                vk::ExternalMemoryHandleTypeFlags::HOST_ALLOCATION_EXT,
                pointer.cast(),
                &mut properties,
            )
            .result()
            .unwrap();
            let memory = self
                .device
                .allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(size)
                        .memory_type_index(self.memory_type(
                            properties.memory_type_bits & self.device.get_buffer_memory_requirements(buffer).memory_type_bits,
                            vk::MemoryPropertyFlags::HOST_VISIBLE,
                        ))
                        .push(
                            &mut vk::ImportMemoryHostPointerInfoEXT::default()
                                .handle_type(vk::ExternalMemoryHandleTypeFlags::HOST_ALLOCATION_EXT)
                                .host_pointer(pointer.cast()),
                        ),
                    None,
                )
                .unwrap();
            self.device.bind_buffer_memory(buffer, memory, 0).unwrap();
            self.imports.push((buffer, memory));
            buffer
        }
    }

    fn stage(&mut self, size: u64) -> (usize, u64) {
        if self.page < self.pages.len() && self.cursor + size > self.pages[self.page].size {
            self.page += 1;
            self.cursor = 0;
        }
        if self.page >= self.pages.len() || self.pages[self.page].size < size {
            let (buffer, memory, pointer) = self.buffer(
                size.max(PAGE).next_power_of_two(),
                vk::BufferUsageFlags::TRANSFER_SRC,
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            );
            let page = Page { buffer, memory, pointer, size: size.max(PAGE).next_power_of_two() };
            if self.page < self.pages.len() {
                let old = std::mem::replace(&mut self.pages[self.page], page);
                unsafe {
                    self.device.destroy_buffer(old.buffer, None);
                    self.device.free_memory(old.memory, None);
                }
            } else {
                self.pages.push(page);
            }
        }
        let offset = self.cursor;
        self.cursor += size.next_multiple_of(16);
        (self.page, offset)
    }

    fn begin(&mut self) {
        self.textures.values_mut().for_each(|texture| texture.used = false);
    }

    fn known(&mut self, key: &Key) -> Option<CommitCounter> {
        self.textures.get_mut(key).and_then(|texture| {
            texture.used = true;
            texture.commit
        })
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
        damage: &[[i32; 4]],
    ) {
        unsafe {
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
                    Texture { image, memory, view, set, width, height, opaque, commit: None, used: true, fresh: true },
                );
            }
            let full = [[0, 0, width as i32, height as i32]];
            let rects = if reusable { damage } else { &full };
            let total = rects.iter().map(|rect| rect[2] as u64 * rect[3] as u64 * 4).sum::<u64>();
            let (page, base) = self.stage(total);
            let destination = self.pages[page].pointer.add(base as usize);
            let mut offset = 0usize;
            for [x, y, w, h] in rects.iter().copied() {
                let (x, y, w, h) = (x as usize, y as usize, w as usize, h as usize);
                let source = pixels.add(y * stride as usize + x * 4);
                if w * 4 == stride as usize {
                    std::ptr::copy_nonoverlapping(source, destination.add(offset), w * 4 * h);
                } else {
                    (0..h).for_each(|row| {
                        std::ptr::copy_nonoverlapping(
                            source.add(row * stride as usize),
                            destination.add(offset + row * w * 4),
                            w * 4,
                        )
                    });
                }
                self.copies.push(
                    vk::BufferImageCopy::default()
                        .buffer_offset(base + offset as u64)
                        .image_subresource(LAYERS)
                        .image_offset(vk::Offset3D { x: x as i32, y: y as i32, z: 0 })
                        .image_extent(vk::Extent3D { width: w as u32, height: h as u32, depth: 1 }),
                );
                offset += w * 4 * h;
            }
            self.uploads.push((key.clone(), page, self.copies.len()));
            let texture = self.textures.get_mut(key).unwrap();
            texture.commit = commit;
            texture.used = true;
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

    fn render(&mut self, destination: vk::Buffer, row: u32) {
        unsafe {
            let device = &self.device;
            let cmd = self.cmd;
            device
                .begin_command_buffer(
                    cmd,
                    &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .unwrap();
            let descriptors = self.descriptors;
            self.textures.retain(|key, texture| {
                let keep = texture.used || *key == Key::White;
                if !keep {
                    device.free_descriptor_sets(descriptors, &[texture.set]).unwrap();
                    device.destroy_image_view(texture.view, None);
                    device.destroy_image(texture.image, None);
                    device.free_memory(texture.memory, None);
                }
                keep
            });
            let mut start = 0;
            for (key, page, end) in &self.uploads {
                let texture = self.textures.get_mut(key).unwrap();
                barrier(
                    device,
                    cmd,
                    texture.image,
                    if texture.fresh { vk::ImageLayout::UNDEFINED } else { vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL },
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    (vk::PipelineStageFlags2::NONE, vk::AccessFlags2::NONE),
                    (vk::PipelineStageFlags2::COPY, vk::AccessFlags2::TRANSFER_WRITE),
                );
                texture.fresh = false;
                device.cmd_copy_buffer_to_image(
                    cmd,
                    self.pages[*page].buffer,
                    texture.image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &self.copies[start..*end],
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
                start = *end;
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
            let area = vk::Rect2D {
                offset: vk::Offset2D { x: 0, y: 0 },
                extent: vk::Extent2D { width: self.width, height: self.height },
            };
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
                device.cmd_bind_descriptor_sets(
                    cmd,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.layout,
                    0,
                    &[self.textures[key].set],
                    &[],
                );
                device.cmd_push_constants(
                    cmd,
                    self.layout,
                    vk::ShaderStageFlags::VERTEX,
                    0,
                    std::slice::from_raw_parts(constants.as_ptr().cast(), 32),
                );
                device.cmd_draw(cmd, 4, 1, 0, 0);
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
                destination,
                &[vk::BufferImageCopy::default()
                    .buffer_row_length(row)
                    .image_subresource(LAYERS)
                    .image_extent(vk::Extent3D { width: self.width, height: self.height, depth: 1 })],
            );
            device.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default().memory_barriers(&[vk::MemoryBarrier2::default()
                    .src_stage_mask(vk::PipelineStageFlags2::COPY)
                    .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                    .dst_stage_mask(vk::PipelineStageFlags2::HOST)
                    .dst_access_mask(vk::AccessFlags2::HOST_READ)]),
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
            device.reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty()).unwrap();
            self.page = 0;
            self.cursor = 0;
            self.copies.clear();
            self.uploads.clear();
            self.quads.clear();
        }
    }

    fn destroy(&self, texture: Texture) {
        unsafe {
            self.device.free_descriptor_sets(self.descriptors, &[texture.set]).unwrap();
            self.device.destroy_image_view(texture.view, None);
            self.device.destroy_image(texture.image, None);
            self.device.free_memory(texture.memory, None);
        }
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        unsafe {
            self.device.device_wait_idle().unwrap();
            let textures = std::mem::take(&mut self.textures);
            textures.into_values().for_each(|texture| self.destroy(texture));
            self.pages.iter().for_each(|page| {
                self.device.destroy_buffer(page.buffer, None);
                self.device.free_memory(page.memory, None);
            });
            self.imports.iter().for_each(|(buffer, memory)| {
                self.device.destroy_buffer(*buffer, None);
                self.device.free_memory(*memory, None);
            });
            self.device.destroy_pipeline(self.pipeline, None);
            self.device.destroy_pipeline_layout(self.layout, None);
            self.device.destroy_descriptor_pool(self.descriptors, None);
            self.device.destroy_descriptor_set_layout(self.set_layout, None);
            self.device.destroy_sampler(self.sampler, None);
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
    framebuffers: [framebuffer::Handle; 2],
    targets: [vk::Buffer; 2],
    row: u32,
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
            .unwrap_or_else(|| {
                primary_gpu(&seat_name)
                    .unwrap()
                    .unwrap_or_else(|| all_gpus(&seat_name).unwrap().into_iter().next().unwrap())
            });
        let device = DrmDeviceFd::new(DeviceFd::from(
            session
                .open(&path, OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK)
                .unwrap(),
        ));

        let resources = device.resource_handles().unwrap();
        let (info, crtc) = resources
            .connectors()
            .iter()
            .map(|handle| device.get_connector(*handle, true).unwrap())
            .find(|info| info.state() == connector::State::Connected && !info.modes().is_empty())
            .map(|info| {
                let crtc = info
                    .encoders()
                    .iter()
                    .map(|encoder| device.get_encoder(*encoder).unwrap())
                    .flat_map(|encoder| resources.filter_crtcs(encoder.possible_crtcs()))
                    .next()
                    .unwrap();
                (info, crtc)
            })
            .unwrap();
        let mode = *info
            .modes()
            .iter()
            .find(|mode| mode.mode_type().contains(ModeTypeFlags::PREFERRED))
            .unwrap_or(&info.modes()[0]);
        let (width, height) = (mode.size().0 as u32, mode.size().1 as u32);
        let mut gpu = Gpu::new(width, height);
        let buffers = [(); 2].map(|()| {
            let mut buffer = device.create_dumb_buffer((width, height), DrmFourcc::Xrgb8888, 32).unwrap();
            let framebuffer = device.add_framebuffer(&buffer, 24, 32).unwrap();
            let pitch = buffer.pitch();
            let mut mapping = device.map_dumb_buffer(&mut buffer).unwrap();
            let (pointer, length) = (mapping.as_mut().as_mut_ptr(), mapping.as_mut().len());
            std::mem::forget(mapping);
            (framebuffer, gpu.import(pointer, length as u64), pitch / 4)
        });
        gpu.begin();
        gpu.upload(&Key::White, None, 1, 1, 4, true, [0xffu8; 4].as_ptr(), &[[0, 0, 1, 1]]);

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

        handle
            .insert_source(ListeningSocketSource::new_auto().unwrap(), |stream, _, state| {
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
            .insert_source(Generic::new(device.clone(), Interest::READ, Mode::Level), |_, _, state| {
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
            })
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
                    input.resume().unwrap();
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
            gpu,
            screen: Screen {
                crtc,
                connector: info.handle(),
                mode,
                framebuffers: buffers.each_ref().map(|buffer| buffer.0),
                targets: buffers.each_ref().map(|buffer| buffer.1),
                row: buffers[0].2,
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
        space.elements().for_each(|window| {
            let location = space.element_location(window).unwrap() - window.geometry().loc;
            with_surface_tree_downward(
                window.toplevel().unwrap().wl_surface(),
                location,
                |_, states, origin| {
                    match states
                        .data_map
                        .get::<RendererSurfaceStateUserData>()
                        .and_then(|data| data.lock().unwrap().view())
                    {
                        Some(view) => TraversalAction::DoChildren(*origin + view.offset),
                        None => TraversalAction::SkipChildren,
                    }
                },
                |surface, states, origin| {
                    let data = states.data_map.get::<RendererSurfaceStateUserData>().unwrap().lock().unwrap();
                    let (Some(view), Some(buffer), Some(size)) = (data.view(), data.buffer(), data.buffer_size()) else {
                        return;
                    };
                    let key = Key::Surface(surface.id());
                    let commit = data.current_commit();
                    let known = gpu.known(&key);
                    if known != Some(commit) {
                        with_buffer_contents(buffer, |pixels, _, shm| {
                            gpu.upload(
                                &key,
                                Some(commit),
                                shm.width as u32,
                                shm.height as u32,
                                shm.stride as u32,
                                shm.format == wl_shm::Format::Xrgb8888,
                                pixels.wrapping_add(shm.offset as usize),
                                &data
                                    .damage_since(known)
                                    .iter()
                                    .map(|rect| [rect.loc.x, rect.loc.y, rect.size.w, rect.size.h])
                                    .collect::<Vec<_>>(),
                            );
                        })
                        .unwrap();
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
        gpu.render(screen.targets[screen.back], screen.row);
        let framebuffer = screen.framebuffers[screen.back];
        screen.back = 1 - screen.back;
        match screen.modeset {
            true => {
                device
                    .set_crtc(screen.crtc, Some(framebuffer), (0, 0), &[screen.connector], Some(screen.mode))
                    .unwrap();
                screen.modeset = false;
                self.frame_done();
            }
            false => {
                device.page_flip(screen.crtc, framebuffer, PageFlipFlags::EVENT, None).unwrap();
                screen.flipping = true;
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
                            state.session.change_vt((symbol - first + 1) as i32).unwrap();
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
                            self.space.elements().for_each(|window| {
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
            if !with_states(surface, |states| {
                states
                    .data_map
                    .get::<XdgToplevelSurfaceData>()
                    .unwrap()
                    .lock()
                    .unwrap()
                    .initial_configure_sent
            }) {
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
    use std::{
        alloc::{Layout, alloc_zeroed, dealloc},
        hint::black_box,
        ops::{Deref, DerefMut},
    };

    const FULL: [f32; 4] = [0.0, 0.0, 1.0, 1.0];
    const GRAY: [u8; 4] = [56, 56, 56, 255];
    const RED: [u8; 4] = [0, 0, 255, 255];
    const GREEN: [u8; 4] = [0, 255, 0, 255];
    const BLUE: [u8; 4] = [255, 0, 0, 255];
    const WHITE: [u8; 4] = [255, 255, 255, 255];

    struct Rig {
        gpu: Gpu,
        buffer: vk::Buffer,
        pointer: *const u8,
    }

    impl Deref for Rig {
        type Target = Gpu;
        fn deref(&self) -> &Gpu {
            &self.gpu
        }
    }

    impl DerefMut for Rig {
        fn deref_mut(&mut self) -> &mut Gpu {
            &mut self.gpu
        }
    }

    impl Rig {
        fn new(width: u32, height: u32) -> Rig {
            let mut gpu = Gpu::new(width, height);
            let (buffer, memory, pointer) = gpu.buffer(
                width as u64 * height as u64 * 4,
                vk::BufferUsageFlags::TRANSFER_DST,
                vk::MemoryPropertyFlags::HOST_VISIBLE
                    | vk::MemoryPropertyFlags::HOST_COHERENT
                    | vk::MemoryPropertyFlags::HOST_CACHED,
            );
            gpu.imports.push((buffer, memory));
            Rig { gpu, buffer, pointer }
        }

        fn render(&mut self) -> *const u8 {
            self.gpu.render(self.buffer, self.gpu.width);
            self.pointer
        }

        fn put(&mut self, id: u32, width: u32, height: u32, stride: u32, opaque: bool, data: &[u8]) {
            self.gpu.upload(
                &Key::Test(id),
                None,
                width,
                height,
                stride,
                opaque,
                data.as_ptr(),
                &[[0, 0, width as i32, height as i32]],
            );
        }

        fn solid(&mut self, id: u32, color: [u8; 4]) {
            self.put(id, 1, 1, 4, true, &color);
        }
    }

    fn pixel(frame: *const u8, width: u32, x: u32, y: u32) -> [u8; 4] {
        unsafe { *(frame.add(((y * width + x) * 4) as usize) as *const [u8; 4]) }
    }

    fn close(actual: [u8; 4], expected: [u8; 4]) -> bool {
        actual.iter().zip(expected).all(|(a, e)| (*a as i32 - e as i32).abs() <= 2)
    }

    #[test]
    fn background_quads_and_blending() {
        let mut rig = Rig::new(64, 48);
        rig.begin();
        rig.put(1, 2, 1, 8, true, &[0, 0, 255, 255, 0, 255, 0, 255]);
        rig.put(2, 1, 1, 4, false, &[0, 0, 128, 128]);
        rig.quad(Key::Test(1), 8.0, 8.0, 16.0, 8.0, FULL);
        rig.quad(Key::Test(2), 40.0, 8.0, 8.0, 8.0, FULL);
        let frame = rig.render();
        assert!(close(pixel(frame, 64, 0, 0), GRAY));
        assert!(close(pixel(frame, 64, 63, 47), GRAY));
        assert!(close(pixel(frame, 64, 10, 12), RED));
        assert!(close(pixel(frame, 64, 22, 12), GREEN));
        assert!(close(pixel(frame, 64, 44, 12), [28, 28, 156, 255]));
        assert!(close(pixel(frame, 64, 30, 12), GRAY));
        rig.begin();
        let frame = rig.render();
        assert!(close(pixel(frame, 64, 10, 12), GRAY));
    }

    #[test]
    fn texture_reuse_and_resize() {
        let mut rig = Rig::new(32, 32);
        let big = [0x80u8; 16 * 16 * 4];
        for size in [4u32, 16, 4] {
            rig.begin();
            rig.put(7, size, size, size * 4, true, &big[..(size * size * 4) as usize]);
            rig.quad(Key::Test(7), 0.0, 0.0, 32.0, 32.0, FULL);
            let frame = rig.render();
            assert!(close(pixel(frame, 32, 16, 16), [128, 128, 128, 255]));
        }
        assert_eq!(rig.textures.len(), 1);
    }

    #[test]
    fn stride_rows_and_one_to_one_mapping() {
        let mut rig = Rig::new(32, 16);
        let mut data = [0xAAu8; 64];
        [RED, GREEN, BLUE, WHITE]
            .iter()
            .enumerate()
            .for_each(|(i, color)| data[i * 4..i * 4 + 4].copy_from_slice(color));
        [WHITE, BLUE, GREEN, RED]
            .iter()
            .enumerate()
            .for_each(|(i, color)| data[32 + i * 4..32 + i * 4 + 4].copy_from_slice(color));
        rig.begin();
        rig.put(1, 4, 2, 32, true, &data);
        rig.quad(Key::Test(1), 10.0, 5.0, 4.0, 2.0, FULL);
        let frame = rig.render();
        [RED, GREEN, BLUE, WHITE]
            .iter()
            .enumerate()
            .for_each(|(i, color)| assert!(close(pixel(frame, 32, 10 + i as u32, 5), *color)));
        [WHITE, BLUE, GREEN, RED]
            .iter()
            .enumerate()
            .for_each(|(i, color)| assert!(close(pixel(frame, 32, 10 + i as u32, 6), *color)));
        assert!(close(pixel(frame, 32, 14, 5), GRAY));
        assert!(close(pixel(frame, 32, 9, 6), GRAY));
        assert!(close(pixel(frame, 32, 10, 7), GRAY));
    }

    #[test]
    fn source_rectangle_selects_sub_image() {
        let mut rig = Rig::new(16, 8);
        let mut data = [0u8; 32];
        (0..8).for_each(|i| data[i * 4..i * 4 + 4].copy_from_slice(&[i as u8 * 32, i as u8 * 32, i as u8 * 32, 255]));
        rig.begin();
        rig.put(1, 8, 1, 32, true, &data);
        rig.quad(Key::Test(1), 2.0, 2.0, 4.0, 1.0, [0.5, 0.0, 1.0, 1.0]);
        rig.quad(Key::Test(1), 2.0, 4.0, 4.0, 1.0, [0.0, 0.0, 0.5, 1.0]);
        let frame = rig.render();
        (0..4).for_each(|i| {
            let right = (4 + i) as u8 * 32;
            let left = i as u8 * 32;
            assert!(close(pixel(frame, 16, 2 + i, 2), [right, right, right, 255]));
            assert!(close(pixel(frame, 16, 2 + i, 4), [left, left, left, 255]));
        });
    }

    #[test]
    fn z_order_and_offscreen_clipping() {
        let mut rig = Rig::new(32, 32);
        rig.begin();
        rig.solid(1, RED);
        rig.solid(2, GREEN);
        rig.quad(Key::Test(1), 4.0, 4.0, 16.0, 16.0, FULL);
        rig.quad(Key::Test(2), 12.0, 12.0, 16.0, 16.0, FULL);
        rig.quad(Key::Test(1), -8.0, -8.0, 16.0, 16.0, FULL);
        rig.quad(Key::Test(2), 28.0, 0.0, 16.0, 4.0, FULL);
        let frame = rig.render();
        assert!(close(pixel(frame, 32, 6, 14), RED));
        assert!(close(pixel(frame, 32, 14, 14), GREEN));
        assert!(close(pixel(frame, 32, 26, 26), GREEN));
        assert!(close(pixel(frame, 32, 28, 4), GRAY));
        assert!(close(pixel(frame, 32, 0, 0), RED));
        assert!(close(pixel(frame, 32, 7, 7), RED));
        assert!(close(pixel(frame, 32, 31, 0), GREEN));
        assert!(close(pixel(frame, 32, 31, 3), GREEN));
        assert!(close(pixel(frame, 32, 31, 4), GRAY));
    }

    #[test]
    fn commit_counter_skips_reupload_and_detects_change() {
        let mut rig = Rig::new(8, 8);
        let mut commit = CommitCounter::default();
        rig.begin();
        assert!(rig.known(&Key::Test(1)).is_none());
        rig.upload(&Key::Test(1), Some(commit), 1, 1, 4, true, RED.as_ptr(), &[[0, 0, 1, 1]]);
        rig.quad(Key::Test(1), 0.0, 0.0, 8.0, 8.0, FULL);
        assert!(close(pixel(rig.render(), 8, 4, 4), RED));
        rig.begin();
        assert!(rig.known(&Key::Test(1)) == Some(commit));
        rig.quad(Key::Test(1), 0.0, 0.0, 8.0, 8.0, FULL);
        assert!(close(pixel(rig.render(), 8, 4, 4), RED));
        commit.increment();
        rig.begin();
        assert!(rig.known(&Key::Test(1)) != Some(commit));
        rig.upload(&Key::Test(1), Some(commit), 1, 1, 4, true, GREEN.as_ptr(), &[[0, 0, 1, 1]]);
        rig.quad(Key::Test(1), 0.0, 0.0, 8.0, 8.0, FULL);
        assert!(close(pixel(rig.render(), 8, 4, 4), GREEN));
    }

    #[test]
    fn many_textures_over_many_frames_and_cleanup() {
        let mut rig = Rig::new(320, 240);
        let color = |k: u32| [(k * 3 % 256) as u8, (k * 7 % 256) as u8, (k * 13 % 256) as u8, 255u8];
        for frame_index in 0..20u32 {
            rig.begin();
            for k in 0..300u32 {
                let tile = color(k + frame_index).repeat(16 * 16);
                rig.put(k, 16, 16, 64, true, &tile);
                rig.quad(Key::Test(k), (k % 20 * 16) as f32, (k / 20 * 16) as f32, 16.0, 16.0, FULL);
            }
            let frame = rig.render();
            for k in 0..300u32 {
                assert!(close(pixel(frame, 320, k % 20 * 16 + 8, k / 20 * 16 + 8), color(k + frame_index)));
            }
            assert_eq!(rig.textures.len(), 300);
        }
        rig.begin();
        let frame = rig.render();
        assert!(close(pixel(frame, 320, 8, 8), GRAY));
        assert_eq!(rig.textures.len(), 0);
    }

    #[test]
    fn partial_damage_updates_only_damaged_rectangles() {
        let mut rig = Rig::new(16, 16);
        let red = RED.repeat(256);
        let green = GREEN.repeat(256);
        rig.begin();
        rig.put(1, 16, 16, 64, true, &red);
        rig.quad(Key::Test(1), 0.0, 0.0, 16.0, 16.0, FULL);
        assert!(close(pixel(rig.render(), 16, 2, 2), RED));
        rig.begin();
        rig.known(&Key::Test(1));
        rig.upload(&Key::Test(1), None, 16, 16, 64, true, green.as_ptr(), &[[4, 4, 8, 8]]);
        rig.quad(Key::Test(1), 0.0, 0.0, 16.0, 16.0, FULL);
        let frame = rig.render();
        [(4, 4), (8, 8), (11, 11), (11, 4), (4, 11)]
            .iter()
            .for_each(|(x, y)| assert!(close(pixel(frame, 16, *x, *y), GREEN)));
        [(3, 4), (12, 4), (4, 12), (4, 3), (2, 2), (15, 15)]
            .iter()
            .for_each(|(x, y)| assert!(close(pixel(frame, 16, *x, *y), RED)));
        let mut padded = [0xAAu8; 96 * 16];
        (0..16).for_each(|row| padded[row * 96..row * 96 + 64].copy_from_slice(&BLUE.repeat(16)));
        rig.begin();
        rig.known(&Key::Test(1));
        rig.upload(
            &Key::Test(1),
            None,
            16,
            16,
            96,
            true,
            padded.as_ptr(),
            &[[0, 12, 16, 4], [0, 0, 2, 2], [14, 0, 2, 2]],
        );
        rig.quad(Key::Test(1), 0.0, 0.0, 16.0, 16.0, FULL);
        let frame = rig.render();
        [(0, 12), (15, 15), (7, 13), (0, 0), (1, 1), (14, 0), (15, 1)]
            .iter()
            .for_each(|(x, y)| assert!(close(pixel(frame, 16, *x, *y), BLUE)));
        [(8, 8), (4, 11), (11, 4)]
            .iter()
            .for_each(|(x, y)| assert!(close(pixel(frame, 16, *x, *y), GREEN)));
        [(3, 3), (13, 3), (2, 5)]
            .iter()
            .for_each(|(x, y)| assert!(close(pixel(frame, 16, *x, *y), RED)));
    }

    #[test]
    fn staging_pages_grow_and_roll_over() {
        let mut rig = Rig::new(16, 16);
        let first = vec![0x80u8; 3000 * 2000 * 4];
        let second = vec![0x40u8; 3000 * 2000 * 4];
        for frame_index in 0..2 {
            rig.begin();
            rig.put(1, 3000, 2000, 12000, true, &first);
            rig.put(2, 3000, 2000, 12000, true, &second);
            rig.quad(Key::Test(1), 0.0, 0.0, 8.0, 16.0, FULL);
            rig.quad(Key::Test(2), 8.0, 0.0, 8.0, 16.0, FULL);
            let frame = rig.render();
            assert!(close(pixel(frame, 16, 2, 8), [128, 128, 128, 255]));
            assert!(close(pixel(frame, 16, 12, 8), [64, 64, 64, 255]));
            assert_eq!(rig.pages.len(), 2, "frame {frame_index}");
        }
    }

    #[test]
    fn many_small_uploads_roll_over_pages() {
        let mut rig = Rig::new(160, 160);
        let tile = |k: u32| [k as u8, (k * 2) as u8, (k * 3) as u8, 255u8].repeat(256 * 256);
        rig.begin();
        for k in 0..100u32 {
            rig.put(k, 256, 256, 1024, true, &tile(k));
            rig.quad(Key::Test(k), (k % 10 * 16) as f32, (k / 10 * 16) as f32, 16.0, 16.0, FULL);
        }
        let frame = rig.render();
        for k in 0..100u32 {
            assert!(close(
                pixel(frame, 160, k % 10 * 16 + 8, k / 10 * 16 + 8),
                [k as u8, (k * 2) as u8, (k * 3) as u8, 255]
            ));
        }
        assert_eq!(rig.pages.len(), 2);
    }

    #[test]
    fn rendering_into_imported_host_memory_matches_readback() {
        let mut rig = Rig::new(64, 48);
        let scene = |rig: &mut Rig, first: bool| {
            rig.begin();
            if first {
                rig.put(1, 2, 1, 8, true, &[0, 0, 255, 255, 0, 255, 0, 255]);
                rig.put(2, 1, 1, 4, false, &[0, 0, 128, 128]);
            } else {
                rig.known(&Key::Test(1));
                rig.known(&Key::Test(2));
            }
            rig.quad(Key::Test(1), 8.0, 8.0, 16.0, 8.0, FULL);
            rig.quad(Key::Test(2), 40.0, 8.0, 8.0, 8.0, FULL);
        };
        scene(&mut rig, true);
        let reference = unsafe { std::slice::from_raw_parts(rig.render(), 64 * 48 * 4) }.to_vec();
        let mut allocations = Vec::new();
        for row in [64usize, 80] {
            let size = (row * 4 * 48).next_multiple_of(4096);
            let layout = Layout::from_size_align(size, 4096).unwrap();
            let memory = unsafe { alloc_zeroed(layout) };
            let buffer = rig.import(memory, size as u64);
            scene(&mut rig, false);
            rig.gpu.render(buffer, row as u32);
            let written = unsafe { std::slice::from_raw_parts(memory, size) };
            for y in 0..48 {
                assert_eq!(&written[y * row * 4..y * row * 4 + 64 * 4], &reference[y * 64 * 4..(y + 1) * 64 * 4]);
                assert!(written[y * row * 4 + 64 * 4..(y + 1) * row * 4].iter().all(|byte| *byte == 0));
            }
            allocations.push((memory, layout));
        }
        drop(rig);
        allocations.into_iter().for_each(|(memory, layout)| unsafe { dealloc(memory, layout) });
    }

    fn report(name: &str, mut samples: Vec<f64>, extra: &str) {
        samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let n = samples.len();
        let at = |q: f64| samples[((n as f64 - 1.0) * q).round() as usize];
        println!(
            "\nBENCH {name} n={n} mean_us={:.1} p50_us={:.1} p95_us={:.1} p99_us={:.1} min_us={:.1} max_us={:.1}{extra}",
            samples.iter().sum::<f64>() / n as f64,
            at(0.5),
            at(0.95),
            at(0.99),
            samples[0],
            samples[n - 1],
        );
    }

    fn time<F: FnMut()>(warmup: usize, runs: usize, mut f: F) -> Vec<f64> {
        (0..warmup).for_each(|_| f());
        (0..runs)
            .map(|_| {
                let start = Instant::now();
                f();
                start.elapsed().as_secs_f64() * 1e6
            })
            .collect()
    }

    fn mean(samples: &[f64]) -> f64 {
        samples.iter().sum::<f64>() / samples.len() as f64
    }

    fn peak_kb() -> u64 {
        std::fs::read_to_string("/proc/self/status")
            .unwrap()
            .lines()
            .find(|line| line.starts_with("VmHWM"))
            .map(|line| line.split_whitespace().nth(1).unwrap().parse().unwrap())
            .unwrap()
    }

    #[test]
    #[ignore]
    fn bench_gpu_init() {
        report("gpu_init_1080p", time(1, 10, || drop(Gpu::new(1920, 1080))), "");
        println!("BENCH_MEM after_gpu_init vmhwm_kb={}", peak_kb());
    }

    #[test]
    #[ignore]
    fn bench_frame_empty() {
        for (w, h) in [(1280u32, 720u32), (1920, 1080), (2560, 1440), (3840, 2160)] {
            let mut rig = Rig::new(w, h);
            let samples = time(10, 100, || {
                rig.begin();
                rig.render();
            });
            let gb = w as f64 * h as f64 * 4.0 / mean(&samples) / 1e3;
            report(&format!("frame_empty_{w}x{h}"), samples, &format!(" pixel_GBps={gb:.2}"));
        }
        println!("BENCH_MEM after_frame_empty vmhwm_kb={}", peak_kb());
    }

    #[test]
    #[ignore]
    fn bench_frame_quads() {
        let tile = vec![0x55u8; 64 * 64 * 4];
        for n in [1u32, 10, 100, 1000] {
            let mut rig = Rig::new(1920, 1080);
            rig.begin();
            (0..n).for_each(|k| rig.put(k, 64, 64, 256, true, &tile));
            rig.render();
            let samples = time(10, 100, || {
                rig.begin();
                for k in 0..n {
                    rig.known(&Key::Test(k));
                    rig.quad(Key::Test(k), (k % 30 * 64) as f32, (k / 30 * 32) as f32, 64.0, 64.0, FULL);
                }
                rig.render();
            });
            report(&format!("frame_quads_{n}_1080p"), samples, "");
        }
        println!("BENCH_MEM after_frame_quads vmhwm_kb={}", peak_kb());
    }

    #[test]
    #[ignore]
    fn bench_frame_fullscreen() {
        for (w, h) in [(1280u32, 720u32), (1920, 1080), (2560, 1440), (3840, 2160)] {
            let mut rig = Rig::new(w, h);
            rig.begin();
            rig.put(1, w, h, w * 4, true, &vec![0x7fu8; (w * h * 4) as usize]);
            rig.render();
            let samples = time(10, 100, || {
                rig.begin();
                rig.known(&Key::Test(1));
                rig.quad(Key::Test(1), 0.0, 0.0, w as f32, h as f32, FULL);
                rig.render();
            });
            let gb = w as f64 * h as f64 * 4.0 / mean(&samples) / 1e3;
            report(&format!("frame_fullscreen_quad_{w}x{h}"), samples, &format!(" pixel_GBps={gb:.2}"));
        }
    }

    #[test]
    #[ignore]
    fn bench_upload_full() {
        for (w, h, runs) in [(256u32, 256u32, 100usize), (1024, 1024, 100), (1920, 1080, 60), (3840, 2160, 30)] {
            let mut rig = Rig::new(1920, 1080);
            let data = vec![0x7fu8; (w * h * 4) as usize];
            let samples = time(5, runs, || {
                rig.begin();
                rig.put(1, w, h, w * 4, true, &data);
                rig.quad(Key::Test(1), 0.0, 0.0, 16.0, 16.0, FULL);
                rig.render();
            });
            let mbps = (w * h * 4) as f64 / mean(&samples);
            report(&format!("upload_full_{w}x{h}"), samples, &format!(" upload_MBps={mbps:.0}"));
        }
        println!("BENCH_MEM after_upload_full vmhwm_kb={}", peak_kb());
    }

    #[test]
    #[ignore]
    fn bench_upload_damage() {
        let (w, h) = (1920u32, 1080u32);
        let data = vec![0x7fu8; (w * h * 4) as usize];
        for (name, rect) in [
            ("64x64", [100, 100, 64, 64]),
            ("512x512", [100, 100, 512, 512]),
            ("1920x64", [0, 100, 1920, 64]),
            ("full", [0, 0, 1920, 1080]),
        ] {
            let mut rig = Rig::new(1920, 1080);
            rig.begin();
            rig.put(1, w, h, w * 4, true, &data);
            rig.render();
            let samples = time(5, 100, || {
                rig.begin();
                rig.known(&Key::Test(1));
                rig.upload(&Key::Test(1), None, w, h, w * 4, true, data.as_ptr(), &[rect]);
                rig.quad(Key::Test(1), 0.0, 0.0, 16.0, 16.0, FULL);
                rig.render();
            });
            let kb = (rect[2] * rect[3] * 4) as f64 / 1024.0;
            report(&format!("upload_damage_{name}_in_1080p"), samples, &format!(" damage_KiB={kb:.0}"));
        }
        println!("BENCH_MEM after_upload_damage vmhwm_kb={}", peak_kb());
    }

    #[test]
    #[ignore]
    fn bench_memcpy_baseline() {
        for (w, h) in [(1920usize, 1080usize), (3840, 2160)] {
            let size = w * h * 4;
            let source = vec![1u8; size];
            let mut destination = vec![0u8; size];
            let samples = time(10, 200, || unsafe {
                std::ptr::copy_nonoverlapping(black_box(source.as_ptr()), destination.as_mut_ptr(), size);
                black_box(&destination);
            });
            let gb = size as f64 / mean(&samples) / 1e3;
            report(&format!("memcpy_frame_{w}x{h}"), samples, &format!(" GBps={gb:.2}"));
        }
    }

    #[test]
    #[ignore]
    fn bench_scanout_paths() {
        for (w, h) in [(1920u32, 1080u32), (3840, 2160)] {
            let size = (w * h * 4) as usize;
            let mut rig = Rig::new(w, h);
            let tile = vec![0x55u8; 256 * 256 * 4];
            rig.begin();
            rig.put(1, 256, 256, 1024, true, &tile);
            rig.render();
            let mut copy = vec![0u8; size];
            let samples = time(10, 100, || {
                rig.begin();
                rig.known(&Key::Test(1));
                rig.quad(Key::Test(1), 100.0, 100.0, 256.0, 256.0, FULL);
                let frame = rig.render();
                unsafe { std::ptr::copy_nonoverlapping(frame, copy.as_mut_ptr(), size) };
                black_box(&copy);
            });
            report(&format!("scanout_readback_then_memcpy_{w}x{h}"), samples, "");
            let layout = Layout::from_size_align(size.next_multiple_of(4096), 4096).unwrap();
            let memory = unsafe { alloc_zeroed(layout) };
            let buffer = rig.import(memory, layout.size() as u64);
            let samples = time(10, 100, || {
                rig.begin();
                rig.known(&Key::Test(1));
                rig.quad(Key::Test(1), 100.0, 100.0, 256.0, 256.0, FULL);
                rig.gpu.render(buffer, w);
                black_box(memory);
            });
            report(&format!("scanout_import_host_pointer_{w}x{h}"), samples, "");
            drop(rig);
            unsafe { dealloc(memory, layout) };
        }
    }

    #[test]
    #[ignore]
    fn bench_texture_churn() {
        let tile = vec![0x55u8; 64 * 64 * 4];
        let mut rig = Rig::new(1920, 1080);
        let (mut create, mut destroy) = (Vec::new(), Vec::new());
        for _ in 0..12 {
            let start = Instant::now();
            rig.begin();
            for k in 0..1000u32 {
                rig.put(k, 64, 64, 256, true, &tile);
                rig.quad(Key::Test(k), (k % 30 * 64) as f32, (k / 30 * 32) as f32, 64.0, 64.0, FULL);
            }
            rig.render();
            create.push(start.elapsed().as_secs_f64() * 1e6);
            let start = Instant::now();
            rig.begin();
            rig.render();
            destroy.push(start.elapsed().as_secs_f64() * 1e6);
        }
        create.remove(0);
        destroy.remove(0);
        report("texture_create_upload_draw_1000", create, "");
        report("texture_destroy_1000", destroy, "");
        println!("BENCH_MEM after_texture_churn vmhwm_kb={}", peak_kb());
    }
}

//! wgpu 渲染层（M2）：设备/队列/Surface、render pipeline、视口变换、顶点上传。
//!
//! 这里不依赖 winit 或任何平台 crate：平台层只负责把「能产出 raw window handle 的对象」
//! 传进 `Renderer::new`，以及驱动 `render`。Android 的 ANativeWindow / iOS 的 CAMetalLayer
//! 后续走同一入口（M5/M6）。

use crate::compute::{ComputeError, ComputeSmoothing};
use crate::format::{DrnFile, ElementKind, Point};
use crate::stroke::Geometry;
use bytemuck::{Pod, Zeroable};
use std::collections::HashMap;
use std::mem::size_of;
use std::ops::Range;
use std::sync::Arc;
use wgpu::util::DeviceExt;

#[derive(Debug, thiserror::Error)]
pub enum RenderError {
    #[error("没有可用的 GPU 适配器")]
    NoAdapter,
    #[error("Surface 与适配器不兼容，拿不到默认配置")]
    NoSurfaceConfig,
    #[error(transparent)]
    CreateSurface(#[from] wgpu::CreateSurfaceError),
    #[error(transparent)]
    RequestDevice(#[from] wgpu::RequestDeviceError),
    #[error("Surface 错误：{0}")]
    Surface(wgpu::SurfaceError),
    #[error(transparent)]
    Compute(#[from] ComputeError),
    #[error("PNG 导出失败：{0}")]
    Png(String),
}

/// 顶点：世界坐标 + RGBA8 归一化颜色（由 stroke 层转换）。
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct Vertex {
    pub position: [f32; 2],
    pub color: [f32; 4],
}

/// 图片四边形的顶点：世界坐标 + UV。
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct ImageVertex {
    pub position: [f32; 2],
    pub uv: [f32; 2],
}

/// 一张已解码的 RGBA8 图片，坐标与 `.drn` 中的 Image 元素一致。
#[derive(Debug, Clone)]
pub struct ImageLayer {
    pub id: u64,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    /// 顺时针旋转角（度），围绕图片中心。
    pub rotation: f32,
    pub pixels: Arc<Vec<u8>>,
    pub pixel_width: u32,
    pub pixel_height: u32,
}

/// 视口对应的世界坐标矩形，用于 culling。
pub fn viewport_bounds(viewport: Viewport, width: u32, height: u32) -> (f32, f32, f32, f32) {    (
        viewport.offset_x,
        viewport.offset_y,
        viewport.offset_x + width as f32 / viewport.zoom,
        viewport.offset_y + height as f32 / viewport.zoom,
    )
}

fn rect_visible(x: f32, y: f32, w: f32, h: f32, b: (f32, f32, f32, f32)) -> bool {
    x <= b.2 && x + w >= b.0 && y <= b.3 && y + h >= b.1
}

pub fn cull_images(layers: Vec<ImageLayer>, b: (f32, f32, f32, f32)) -> Vec<ImageLayer> {
    layers
        .into_iter()
        .filter(|l| {
            // 旋转后用外接圆做保守裁剪，宁可多画不漏画。
            let cx = l.x + l.width / 2.0;
            let cy = l.y + l.height / 2.0;
            let radius = (l.width * l.width + l.height * l.height).sqrt() / 2.0;
            cx + radius >= b.0 && cx - radius <= b.2 && cy + radius >= b.1 && cy - radius <= b.3
        })
        .collect()
}

pub fn cull_frames(layers: Vec<FrameLayer>, b: (f32, f32, f32, f32)) -> Vec<FrameLayer> {
    layers
        .into_iter()
        .filter(|l| rect_visible(l.x, l.y, l.width, l.height, b))
        .collect()
}

/// 一个 Frame 的可见边框（标题在桌面由 DOM 呈现）。
#[derive(Debug, Clone)]
pub struct FrameLayer {
    pub id: u64,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub color: u32,
    /// 折叠的 Frame 只画一个紧凑芯片，不是整块边框。
    pub collapsed: bool,
}

/// RGBA8888（高字节 RGB）转 shader 用的浮点色。
fn rgba_f32(color: u32) -> [f32; 4] {
    [
        ((color >> 24) & 0xff) as f32 / 255.0,
        ((color >> 16) & 0xff) as f32 / 255.0,
        ((color >> 8) & 0xff) as f32 / 255.0,
        (color & 0xff) as f32 / 255.0,
    ]
}

/// Frame 边框按世界矩形提取；边框厚度在渲染时按 zoom 换算以保持屏幕宽度恒定。
pub fn decode_frame_layers(doc: &DrnFile) -> Vec<FrameLayer> {
    let regions = crate::format::collapsed_regions(doc);
    doc.elements
        .iter()
        .filter(|element| !crate::format::element_hidden(element, &regions))
        .filter_map(|element| match &element.kind {
            // 折叠的 Frame 只画一个紧凑芯片（Android 端无 DOM 覆盖层，靠它表示可展开）。
            ElementKind::Frame(frame) if frame.collapsed => Some(FrameLayer {
                id: element.id,
                x: frame.x,
                y: frame.y - 26.0,
                width: (frame.title.chars().count() as f32 * 14.0 + 48.0).max(96.0),
                height: 26.0,
                color: 0xf9a825ff,
                collapsed: true,
            }),
            ElementKind::Frame(frame) => Some(FrameLayer {
                id: element.id,
                x: frame.x,
                y: frame.y,
                width: frame.width,
                height: frame.height,
                color: 0x7aa2f7ff,
                collapsed: false,
            }),
            _ => None,
        })
        .collect()
}

fn frame_vertices(layers: &[FrameLayer], zoom: f32) -> Vec<Vertex> {
    let t = 2.0 / zoom.max(0.01);
    let mut out = Vec::with_capacity(layers.len() * 24);
    for layer in layers {
        let c = rgba_f32(layer.color);
        let (x, y, w, h) = (layer.x, layer.y, layer.width, layer.height);
        let rects = [
            (x, y, w, t),
            (x, y + h - t, w, t),
            (x, y, t, h),
            (x + w - t, y, t, h),
        ];
        for (rx, ry, rw, rh) in rects {
            out.extend_from_slice(&[
                Vertex { position: [rx, ry], color: c },
                Vertex { position: [rx + rw, ry], color: c },
                Vertex { position: [rx, ry + rh], color: c },
                Vertex { position: [rx + rw, ry], color: c },
                Vertex { position: [rx + rw, ry + rh], color: c },
                Vertex { position: [rx, ry + rh], color: c },
            ]);
        }
    }
    out
}

/// 从文档中解码全部 Image 元素，按 z 升序供渲染器绘制（图片在笔画之下）。
pub fn decode_image_layers(doc: &DrnFile) -> Vec<ImageLayer> {
    let regions = crate::format::collapsed_regions(doc);
    let mut images: Vec<(i32, ImageLayer)> = Vec::new();
    for element in &doc.elements {
        let ElementKind::Image(image) = &element.kind else {
            continue;
        };
        if crate::format::element_hidden(element, &regions) {
            continue;
        }
        let decoded = match image::load_from_memory(&image.data) {
            Ok(img) => img.to_rgba8(),
            Err(_) => continue,
        };
        let (w, h) = decoded.dimensions();
        images.push((
            element.z,
            ImageLayer {
                id: element.id,
                x: image.x,
                y: image.y,
                width: image.width,
                height: image.height,
                rotation: image.rotation,
                pixels: Arc::new(decoded.into_raw()),
                pixel_width: w,
                pixel_height: h,
            },
        ));
    }
    images.sort_by_key(|(z, _)| *z);
    images.into_iter().map(|(_, layer)| layer).collect()
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct Uniforms {
    view: [f32; 4],
    viewport: [f32; 4],
}

/// 视口只做坐标变换，不写回 `.drn`（设计文档 §4.3）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Viewport {
    pub offset_x: f32,
    pub offset_y: f32,
    pub zoom: f32,
}

impl Default for Viewport {
    fn default() -> Self {
        Self {
            offset_x: 0.0,
            offset_y: 0.0,
            zoom: 1.0,
        }
    }
}

impl Viewport {
    pub fn new(offset_x: f32, offset_y: f32, zoom: f32) -> Self {
        Self {
            offset_x,
            offset_y,
            zoom: zoom.max(f32::EPSILON),
        }
    }

    pub fn screen_to_world(&self, sx: f32, sy: f32) -> (f32, f32) {
        (
            sx / self.zoom + self.offset_x,
            sy / self.zoom + self.offset_y,
        )
    }

    pub fn world_to_screen(&self, wx: f32, wy: f32) -> (f32, f32) {
        (
            (wx - self.offset_x) * self.zoom,
            (wy - self.offset_y) * self.zoom,
        )
    }

    fn uniforms(&self, width: u32, height: u32) -> Uniforms {
        Uniforms {
            view: [self.offset_x, self.offset_y, self.zoom, 0.0],
            viewport: [width as f32, height as f32, 0.0, 0.0],
        }
    }
}

/// 持有 Surface 的生命周期；窗口销毁前必须先 drop Renderer（§4.2）。
pub struct Renderer {
    surface: wgpu::Surface<'static>,
    device: Arc<wgpu::Device>,
    queue: Arc<wgpu::Queue>,
    compute: ComputeSmoothing,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    bind_group: wgpu::BindGroup,
    image_pipeline: wgpu::RenderPipeline,
    image_bind_group_layout: wgpu::BindGroupLayout,
    image_sampler: wgpu::Sampler,
    image_textures: HashMap<u64, (wgpu::Texture, wgpu::BindGroup)>,
    image_vertex_buffer: Option<wgpu::Buffer>,
    image_vertex_capacity: usize,
    frame_vertex_buffer: Option<wgpu::Buffer>,
    frame_vertex_capacity: usize,
    uniform_buffer: wgpu::Buffer,
    vertex_buffer: Option<wgpu::Buffer>,
    vertex_capacity: usize,
    adapter_name: String,
}

impl Renderer {
    /// 泛型窗口句柄：只要实现 raw-window-handle 的 HasWindowHandle + HasDisplayHandle 即可。
    pub async fn new<T: wgpu::WindowHandle + 'static>(
        window: T,
        width: u32,
        height: u32,
    ) -> Result<Self, RenderError> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::default());
        let surface = instance.create_surface(window)?;
        Self::from_surface(&instance, surface, width, height).await
    }

    /// 从已创建好的 Surface 初始化设备与管线，供平台层用 raw handle 构造 Surface 后复用。
    async fn from_surface(
        instance: &wgpu::Instance,
        surface: wgpu::Surface<'static>,
        width: u32,
        height: u32,
    ) -> Result<Self, RenderError> {
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: Some(&surface),
                force_fallback_adapter: false,
            })
            .await
            .ok_or(RenderError::NoAdapter)?;

        let adapter_info = adapter.get_info();
        let adapter_name = format!("{:?} / {}", adapter_info.backend, adapter_info.name);
        let (device, queue) = adapter
            .request_device(
                &wgpu::DeviceDescriptor {
                    label: None,
                    required_features: wgpu::Features::empty(),
                    required_limits: wgpu::Limits::default(),
                },
                None,
            )
            .await?;
        let device = Arc::new(device);
        let queue = Arc::new(queue);
        let compute = ComputeSmoothing::new(device.clone(), queue.clone());

        let config = surface
            .get_default_config(&adapter, width.max(1), height.max(1))
            .ok_or(RenderError::NoSurfaceConfig)?;
        surface.configure(&device, &config);

        let uniform_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("drn uniforms"),
            contents: bytemuck::bytes_of(&Uniforms {
                view: [0.0, 0.0, 1.0, 0.0],
                viewport: [width as f32, height as f32, 0.0, 0.0],
            }),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &bind_group_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buffer.as_entire_binding(),
            }],
        });

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("drn stroke shader"),
            source: wgpu::ShaderSource::Wgsl(
                include_str!("../shaders/stroke.wgsl").to_string().into(),
            ),
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[&bind_group_layout],
            push_constant_ranges: &[],
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("drn stroke pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: "vs_main",
                compilation_options: Default::default(),
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: size_of::<Vertex>() as u64,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x4],
                }],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                // 端点/拐角处三角形绕序不固定，禁用背面剔除。
                cull_mode: None,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: "fs_main",
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: config.format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview: None,
        });

        // ---- 图片管线：图片画在笔画之下，批注才不会被 DOM 图片层遮住 ----
        let image_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("drn image shader"),
            source: wgpu::ShaderSource::Wgsl(
                include_str!("../shaders/image.wgsl").to_string().into(),
            ),
        });
        let image_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: None,
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::VERTEX,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 2,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                ],
            });
        let image_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: None,
                bind_group_layouts: &[&image_bind_group_layout],
                push_constant_ranges: &[],
            });
        let image_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("drn image pipeline"),
            layout: Some(&image_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &image_shader,
                entry_point: "vs_main",
                compilation_options: Default::default(),
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: size_of::<ImageVertex>() as u64,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x2],
                }],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                cull_mode: None,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &image_shader,
                entry_point: "fs_main",
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: config.format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview: None,
        });
        let image_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        Ok(Self {
            surface,
            device,
            queue,
            compute,
            config,
            pipeline,
            bind_group,
            image_pipeline,
            image_bind_group_layout,
            image_sampler,
            image_textures: HashMap::new(),
            image_vertex_buffer: None,
            image_vertex_capacity: 0,
            frame_vertex_buffer: None,
            frame_vertex_capacity: 0,
            uniform_buffer,
            vertex_buffer: None,
            vertex_capacity: 0,
            adapter_name,
        })
    }

    /// M5：Android 原生壳把 ANativeWindow* 传进来，直接构造 wgpu Surface。
    ///
    /// # Safety
    /// `native_window` 必须是仍存活的 `ANativeWindow*`，且在返回的 Renderer 被 drop 之前保持有效。
    pub unsafe fn from_android_native_window(
        native_window: *mut std::ffi::c_void,
        width: u32,
        height: u32,
    ) -> Result<Self, RenderError> {
        use wgpu::rwh::{AndroidDisplayHandle, AndroidNdkWindowHandle, RawDisplayHandle, RawWindowHandle};
        let ptr = std::ptr::NonNull::new(native_window).ok_or(RenderError::NoSurfaceConfig)?;
        let raw_window = RawWindowHandle::AndroidNdk(AndroidNdkWindowHandle::new(ptr));
        let raw_display = RawDisplayHandle::Android(AndroidDisplayHandle::new());
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::default());
        let surface = instance.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
            raw_window_handle: raw_window,
            raw_display_handle: raw_display,
        })?;
        pollster::block_on(Self::from_surface(&instance, surface, width, height))
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        let (width, height) = (width.max(1), height.max(1));
        if self.config.width == width && self.config.height == height {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
    }

    /// 窗口状态切换（全屏 / DPI 变化）后强制重建 swapchain，尺寸不变也要调。
    pub fn reconfigure(&mut self) {
        self.surface.configure(&self.device, &self.config);
    }

    fn ensure_vertex_capacity(&mut self, needed: usize) {
        if needed <= self.vertex_capacity && self.vertex_buffer.is_some() {
            return;
        }
        let capacity = needed.max(64).next_power_of_two();
        self.vertex_buffer = Some(self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("drn stroke vertices"),
            size: (capacity * size_of::<Vertex>()) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        }));
        self.vertex_capacity = capacity;
    }

    fn ensure_image_vertex_capacity(&mut self, needed: usize) {
        if needed <= self.image_vertex_capacity && self.image_vertex_buffer.is_some() {
            return;
        }
        let capacity = needed.max(24).next_power_of_two();
        self.image_vertex_buffer = Some(self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("drn image vertices"),
            size: (capacity * size_of::<ImageVertex>()) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        }));
        self.image_vertex_capacity = capacity;
    }

    /// 纹理按元素 id 缓存：图片字节不变就不重复上传。
    fn ensure_image_texture(&mut self, layer: &ImageLayer) {
        if self.image_textures.contains_key(&layer.id) {
            return;
        }
        let (w, h) = (layer.pixel_width.max(1), layer.pixel_height.max(1));
        let bytes_per_row = (w * 4).div_ceil(256) * 256;
        let mut padded = vec![0u8; (bytes_per_row * h) as usize];
        for row in 0..h as usize {
            let src = &layer.pixels[row * w as usize * 4..(row + 1) * w as usize * 4];
            let dst = &mut padded[row * bytes_per_row as usize..][..w as usize * 4];
            dst.copy_from_slice(src);
        }
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("drn image texture"),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        self.queue.write_texture(
            wgpu::ImageCopyTexture {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &padded,
            wgpu::ImageDataLayout {
                offset: 0,
                bytes_per_row: Some(bytes_per_row),
                rows_per_image: Some(h),
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &self.image_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.uniform_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.image_sampler),
                },
            ],
        });
        self.image_textures.insert(layer.id, (texture, bind_group));
    }

    fn ensure_frame_vertex_capacity(&mut self, needed: usize) {
        if needed <= self.frame_vertex_capacity && self.frame_vertex_buffer.is_some() {
            return;
        }
        let capacity = needed.max(96).next_power_of_two();
        self.frame_vertex_buffer = Some(self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("drn frame vertices"),
            size: (capacity * size_of::<Vertex>()) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        }));
        self.frame_vertex_capacity = capacity;
    }

    /// 保持旧接口：无图片时等价于 render_with_images。
    pub fn render(
        &mut self,
        geometry: &Geometry,
        viewport: Viewport,
    ) -> Result<(), RenderError> {
        self.render_with_images(geometry, &[], &[], viewport)
    }

    /// 上传 uniform / 顶点数据，返回 Frame 顶点数与每张图片的绘制范围。
    fn upload_draw_data(
        &mut self,
        geometry: &Geometry,
        images: &[ImageLayer],
        frames: &[FrameLayer],
        viewport: Viewport,
        width: u32,
        height: u32,
    ) -> (u32, Vec<(u64, Range<u32>)>) {
        self.queue.write_buffer(
            &self.uniform_buffer,
            0,
            bytemuck::bytes_of(&viewport.uniforms(width, height)),
        );
        if !geometry.vertices.is_empty() {
            self.ensure_vertex_capacity(geometry.vertices.len());
            if let Some(buffer) = &self.vertex_buffer {
                self.queue
                    .write_buffer(buffer, 0, bytemuck::cast_slice(&geometry.vertices));
            }
        }
        let mut image_draws: Vec<(u64, Range<u32>)> = Vec::with_capacity(images.len());
        if !images.is_empty() {
            let mut vertices = Vec::with_capacity(images.len() * 6);
            for layer in images {
                let start = vertices.len() as u32;
                let (x, y, w, h) = (layer.x, layer.y, layer.width, layer.height);
                let cx = x + w / 2.0;
                let cy = y + h / 2.0;
                let angle = layer.rotation.to_radians();
                let (sin, cos) = angle.sin_cos();
                let corner = |dx: f32, dy: f32| [cx + dx * cos - dy * sin, cy + dx * sin + dy * cos];
                let tl = corner(-w / 2.0, -h / 2.0);
                let tr = corner(w / 2.0, -h / 2.0);
                let bl = corner(-w / 2.0, h / 2.0);
                let br = corner(w / 2.0, h / 2.0);
                vertices.extend_from_slice(&[
                    ImageVertex { position: tl, uv: [0.0, 0.0] },
                    ImageVertex { position: tr, uv: [1.0, 0.0] },
                    ImageVertex { position: bl, uv: [0.0, 1.0] },
                    ImageVertex { position: tr, uv: [1.0, 0.0] },
                    ImageVertex { position: br, uv: [1.0, 1.0] },
                    ImageVertex { position: bl, uv: [0.0, 1.0] },
                ]);
                image_draws.push((layer.id, start..start + 6));
            }
            self.ensure_image_vertex_capacity(vertices.len());
            if let Some(buffer) = &self.image_vertex_buffer {
                self.queue
                    .write_buffer(buffer, 0, bytemuck::cast_slice(&vertices));
            }
            for layer in images {
                self.ensure_image_texture(layer);
            }
        }
        let frame_vertex_count = if frames.is_empty() {
            0
        } else {
            let vertices = frame_vertices(frames, viewport.zoom);
            self.ensure_frame_vertex_capacity(vertices.len());
            if let Some(buffer) = &self.frame_vertex_buffer {
                self.queue
                    .write_buffer(buffer, 0, bytemuck::cast_slice(&vertices));
            }
            vertices.len() as u32
        };
        (frame_vertex_count, image_draws)
    }

    /// 把图片 → Frame → 笔画三段绘制录进同一个 render pass。
    fn record_pass(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        geometry: &Geometry,
        frame_vertex_count: u32,
        image_draws: &[(u64, Range<u32>)],
    ) {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("drn pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color {
                        r: 0.09,
                        g: 0.09,
                        b: 0.10,
                        a: 1.0,
                    }),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        if !image_draws.is_empty() {
            if let Some(buffer) = &self.image_vertex_buffer {
                pass.set_pipeline(&self.image_pipeline);
                pass.set_vertex_buffer(0, buffer.slice(..));
                for (id, range) in image_draws {
                    if let Some((_, bind_group)) = self.image_textures.get(id) {
                        pass.set_bind_group(0, bind_group, &[]);
                        pass.draw(range.clone(), 0..1);
                    }
                }
            }
        }
        if frame_vertex_count > 0 {
            if let Some(buffer) = &self.frame_vertex_buffer {
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, &self.bind_group, &[]);
                pass.set_vertex_buffer(0, buffer.slice(..));
                pass.draw(0..frame_vertex_count, 0..1);
            }
        }
        if !geometry.vertices.is_empty() {
            if let Some(buffer) = &self.vertex_buffer {
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, &self.bind_group, &[]);
                pass.set_vertex_buffer(0, buffer.slice(..));
                for range in &geometry.ranges {
                    pass.draw(range.clone(), 0..1);
                }
            }
        }
    }

    /// 图片 → Frame 边框 → 笔画：批注自然落在图片之上。
    pub fn render_with_images(
        &mut self,
        geometry: &Geometry,
        images: &[ImageLayer],
        frames: &[FrameLayer],
        viewport: Viewport,
    ) -> Result<(), RenderError> {
        self.render_with_images_inner(geometry, images, frames, viewport, true)
    }

    /// Surface 丢失/过期时重配一次再画，避免窗口全屏/最大化后黑屏或透明。
    fn render_with_images_inner(
        &mut self,
        geometry: &Geometry,
        images: &[ImageLayer],
        frames: &[FrameLayer],
        viewport: Viewport,
        retry: bool,
    ) -> Result<(), RenderError> {
        let (frame_vertex_count, image_draws) = self.upload_draw_data(
            geometry,
            images,
            frames,
            viewport,
            self.config.width,
            self.config.height,
        );
        let frame = match self.surface.get_current_texture() {
            Ok(frame) => frame,
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                self.surface.configure(&self.device, &self.config);
                if retry {
                    return self.render_with_images_inner(geometry, images, frames, viewport, false);
                }
                return Ok(());
            }
            Err(e) => return Err(RenderError::Surface(e)),
        };
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        self.record_pass(&mut encoder, &view, geometry, frame_vertex_count, &image_draws);
        self.queue.submit([encoder.finish()]);
        frame.present();
        Ok(())
    }

    /// 当前 Surface 尺寸，供导出默认使用。
    pub fn size(&self) -> (u32, u32) {
        (self.config.width, self.config.height)
    }

    /// §6.6：把当前视口离屏渲染成 PNG 字节（不占用 Surface）。
    pub fn render_to_png(
        &mut self,
        geometry: &Geometry,
        images: &[ImageLayer],
        frames: &[FrameLayer],
        viewport: Viewport,
        width: u32,
        height: u32,
    ) -> Result<Vec<u8>, RenderError> {
        let (frame_vertex_count, image_draws) =
            self.upload_draw_data(geometry, images, frames, viewport, width, height);
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("drn export texture"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.config.format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        self.record_pass(&mut encoder, &view, geometry, frame_vertex_count, &image_draws);
        let bytes_per_row = (width * 4).div_ceil(256) * 256;
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("drn export buffer"),
            size: (bytes_per_row * height) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(
            wgpu::ImageCopyTexture {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::ImageCopyBuffer {
                buffer: &buffer,
                layout: wgpu::ImageDataLayout {
                    offset: 0,
                    bytes_per_row: Some(bytes_per_row),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit([encoder.finish()]);
        // wgpu 0.20 的 map_async 是回调式，poll 等映射完成。
        let slice = buffer.slice(..);
        slice.map_async(wgpu::MapMode::Read, |_| {});
        self.device.poll(wgpu::Maintain::Wait);
        let mapped = slice.get_mapped_range();
        let mut pixels = Vec::with_capacity((width * height * 4) as usize);
        for row in 0..height as usize {
            let start = row * bytes_per_row as usize;
            pixels.extend_from_slice(&mapped[start..start + width as usize * 4]);
        }
        drop(mapped);
        buffer.unmap();

        // Surface 常见 BGRA，离线 PNG 需要转回 RGBA。
        if matches!(
            self.config.format,
            wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb
        ) {
            for p in pixels.as_chunks_mut::<4>().0 {
                p.swap(0, 2);
            }
        }
        let rgba = image::RgbaImage::from_raw(width, height, pixels)
            .ok_or_else(|| RenderError::Png("像素缓冲尺寸不匹配".to_string()))?;
        let mut out = Vec::new();
        image::DynamicImage::ImageRgba8(rgba)
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .map_err(|e| RenderError::Png(e.to_string()))?;
        Ok(out)
    }

    /// M4：用 compute shader 平滑点列，再接 CPU Douglas-Peucker 简化。
    pub fn preprocess(&self, points: &[Point], epsilon: f32) -> Result<Vec<Point>, RenderError> {
        let smoothed = self.compute.smooth(points)?;
        Ok(crate::compute::simplify(&smoothed, epsilon))
    }

    /// 实际使用的 GPU 后端与设备名，供 M0/M2 的「后端可用」验收打印。
    pub fn adapter_name(&self) -> &str {
        &self.adapter_name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewport_transforms_roundtrip() {
        let vp = Viewport::new(100.0, -50.0, 2.0);
        let (wx, wy) = vp.screen_to_world(40.0, 20.0);
        assert_eq!((wx, wy), (120.0, -40.0));
        let (sx, sy) = vp.world_to_screen(wx, wy);
        assert!((sx - 40.0).abs() < 1e-6 && (sy - 20.0).abs() < 1e-6);
    }

    #[test]
    fn vertex_layout_matches_shader_locations() {
        assert_eq!(size_of::<Vertex>(), 24);
        assert_eq!(size_of::<ImageVertex>(), 16);
    }

    #[test]
    fn decode_image_layers_from_drn_document() {
        use crate::format::{Element, Image as FImage, ImageFormat};
        let rgba = vec![255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255];
        let img = image::ImageBuffer::from_raw(2, 2, rgba.clone()).unwrap();
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let doc = DrnFile {
            elements: vec![Element {
                id: 7,
                z: 0,
                compressed: false,
                kind: ElementKind::Image(FImage {
                    x: 10.0,
                    y: 20.0,
                    width: 100.0,
                    height: 50.0,
                    rotation: 0.0,
                    format: ImageFormat::Png,
                    data: png,
                }),
            }],
            ..Default::default()
        };
        let layers = decode_image_layers(&doc);
        assert_eq!(layers.len(), 1);
        assert_eq!(layers[0].id, 7);
        assert_eq!((layers[0].pixel_width, layers[0].pixel_height), (2, 2));
        assert_eq!(&*layers[0].pixels, &rgba);
    }
}

//! wgpu 渲染层（M2）：设备/队列/Surface、render pipeline、视口变换、顶点上传。
//!
//! 这里不依赖 winit 或任何平台 crate：平台层只负责把「能产出 raw window handle 的对象」
//! 传进 `Renderer::new`，以及驱动 `render`。Android 的 ANativeWindow / iOS 的 CAMetalLayer
//! 后续走同一入口（M5/M6）。

use crate::compute::{ComputeError, ComputeSmoothing};
use crate::format::Point;
use crate::stroke::Geometry;
use bytemuck::{Pod, Zeroable};
use std::mem::size_of;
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
}

/// 顶点：世界坐标 + RGBA8 归一化颜色（由 stroke 层转换）。
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct Vertex {
    pub position: [f32; 2],
    pub color: [f32; 4],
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

        Ok(Self {
            surface,
            device,
            queue,
            compute,
            config,
            pipeline,
            bind_group,
            uniform_buffer,
            vertex_buffer: None,
            vertex_capacity: 0,
            adapter_name,
        })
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

    pub fn render(
        &mut self,
        geometry: &Geometry,
        viewport: Viewport,
    ) -> Result<(), RenderError> {
        self.queue.write_buffer(
            &self.uniform_buffer,
            0,
            bytemuck::bytes_of(&viewport.uniforms(self.config.width, self.config.height)),
        );

        if !geometry.vertices.is_empty() {
            self.ensure_vertex_capacity(geometry.vertices.len());
            if let Some(buffer) = &self.vertex_buffer {
                self.queue
                    .write_buffer(buffer, 0, bytemuck::cast_slice(&geometry.vertices));
            }
        }

        let frame = match self.surface.get_current_texture() {
            Ok(frame) => frame,
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                self.surface.configure(&self.device, &self.config);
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

        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("drn pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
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

        self.queue.submit([encoder.finish()]);
        frame.present();
        Ok(())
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
    }
}

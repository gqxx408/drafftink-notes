//! M4：WGSL compute shader 承担笔迹平滑；Douglas-Peucker 简化在 CPU 侧完成。
//!
//! 为什么 DP 不上 GPU：经典 DP 是递归二分、强顺序依赖，硬塞进 compute 反而更难验证。
//! 这里先让 compute 做它擅长的「每点独立 5 点移动平均 + 压感平滑」，DP 用 CPU 紧随其后，
//! 基准见 `drn_bench`。若真机证明收益不足，按 ADR-005 可直接退回 CPU 路径。

use crate::format::Point;
use bytemuck::{Pod, Zeroable};
use std::sync::{mpsc, Arc};
use wgpu::util::DeviceExt;
use std::mem::size_of;

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct GpuPoint {
    x: f32,
    y: f32,
    pressure: f32,
    pad: f32,
}

impl From<Point> for GpuPoint {
    fn from(p: Point) -> Self {
        Self {
            x: p.x,
            y: p.y,
            pressure: p.pressure,
            pad: 0.0,
        }
    }
}

impl From<GpuPoint> for Point {
    fn from(p: GpuPoint) -> Self {
        Self {
            x: p.x,
            y: p.y,
            pressure: p.pressure,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ComputeError {
    #[error("compute shader 编译失败：{0}")]
    Shader(String),
    #[error("GPU 缓冲映射失败：{0}")]
    Map(String),
}

/// compute 管线。持有 Arc<Device>/Arc<Queue>，方便嵌进同样持有 Arc 的 Renderer。
pub struct ComputeSmoothing {
    device: Arc<wgpu::Device>,
    queue: Arc<wgpu::Queue>,
    pipeline: wgpu::ComputePipeline,
    bind_group_layout: wgpu::BindGroupLayout,
}

impl ComputeSmoothing {
    pub fn new(device: Arc<wgpu::Device>, queue: Arc<wgpu::Queue>) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("drn smooth shader"),
            source: wgpu::ShaderSource::Wgsl(
                include_str!("../shaders/smooth.wgsl").to_string().into(),
            ),
        });
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("drn smooth bindings"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: false },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[&bind_group_layout],
            push_constant_ranges: &[],
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("drn smooth pipeline"),
            layout: Some(&layout),
            module: &module,
            entry_point: "main",
            compilation_options: Default::default(),
        });
        Self {
            device,
            queue,
            pipeline,
            bind_group_layout,
        }
    }

    /// 同步平滑：输入 x/y/pressure，输出同等长度的点列（内部 poll 等待 GPU 完成）。
    pub fn smooth(&self, points: &[Point]) -> Result<Vec<Point>, ComputeError> {
        if points.is_empty() {
            return Ok(Vec::new());
        }
        let gpu_points: Vec<GpuPoint> = points.iter().copied().map(GpuPoint::from).collect();
        let size = (gpu_points.len() * size_of::<GpuPoint>()) as u64;

        let input = self.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("drn smooth input"),
            contents: bytemuck::cast_slice(&gpu_points),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        });
        let output = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("drn smooth output"),
            size,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        // MAP_READ 不能与 STORAGE 共用同一 buffer，必须经 staging 回读。
        let staging = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("drn smooth staging"),
            size,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &self.bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: input.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: output.as_entire_binding(),
                },
            ],
        });

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor::default());
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &bind_group, &[]);
            pass.dispatch_workgroups(gpu_points.len().div_ceil(64) as u32, 1, 1);
        }
        encoder.copy_buffer_to_buffer(&output, 0, &staging, 0, size);
        self.queue.submit([encoder.finish()]);

        let slice = staging.slice(..);
        let (tx, rx) = mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = tx.send(result);
        });
        self.device.poll(wgpu::Maintain::Wait);
        rx.recv()
            .map_err(|e| ComputeError::Map(e.to_string()))?
            .map_err(|e| ComputeError::Map(e.to_string()))?;

        let view = slice.get_mapped_range();
        let mapped: &[GpuPoint] = bytemuck::cast_slice(&view);
        let result: Vec<Point> = mapped.iter().copied().map(Point::from).collect();
        drop(view);
        staging.unmap();
        Ok(result)
    }
}

/// Douglas-Peucker 简化：垂直距离阈值下的迭代二分，保留端点与压感。
pub fn simplify(points: &[Point], epsilon: f32) -> Vec<Point> {
    if points.len() <= 2 || epsilon <= 0.0 {
        return points.to_vec();
    }
    let eps2 = epsilon * epsilon;
    let mut keep = vec![false; points.len()];
    keep[0] = true;
    keep[points.len() - 1] = true;
    let mut stack = vec![(0usize, points.len() - 1)];

    while let Some((start, end)) = stack.pop() {
        if end <= start + 1 {
            continue;
        }
        let a = points[start];
        let b = points[end];
        let dx = b.x - a.x;
        let dy = b.y - a.y;
        let seg_len2 = dx * dx + dy * dy;
        let mut farthest = 0.0f32;
        let mut index = start;
        for (i, p) in points.iter().enumerate().take(end).skip(start + 1) {
            let p = *p;
            let d2 = if seg_len2 < 1e-12 {
                let ex = p.x - a.x;
                let ey = p.y - a.y;
                ex * ex + ey * ey
            } else {
                let t = (((p.x - a.x) * dx + (p.y - a.y) * dy) / seg_len2).clamp(0.0, 1.0);
                let ex = p.x - (a.x + t * dx);
                let ey = p.y - (a.y + t * dy);
                ex * ex + ey * ey
            };
            if d2 > farthest {
                farthest = d2;
                index = i;
            }
        }
        if farthest > eps2 {
            keep[index] = true;
            stack.push((start, index));
            stack.push((index, end));
        }
    }

    points
        .iter()
        .zip(keep)
        .filter_map(|(p, k)| k.then_some(*p))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simplify_keeps_endpoints_and_drops_collinear_points() {
        let points: Vec<Point> = (0..=10)
            .map(|i| Point {
                x: i as f32,
                y: 0.0,
                pressure: 0.5,
            })
            .collect();
        let simplified = simplify(&points, 0.01);
        assert_eq!(simplified.len(), 2);
        assert_eq!(simplified[0].x, 0.0);
        assert_eq!(simplified[1].x, 10.0);
    }

    #[test]
    fn simplify_preserves_sharp_corner() {
        let points = vec![
            Point { x: 0.0, y: 0.0, pressure: 0.2 },
            Point { x: 1.0, y: 0.0, pressure: 0.3 },
            Point { x: 2.0, y: 5.0, pressure: 0.4 },
            Point { x: 3.0, y: 0.0, pressure: 0.5 },
            Point { x: 4.0, y: 0.0, pressure: 0.6 },
        ];
        let simplified = simplify(&points, 0.5);
        assert!(simplified.iter().any(|p| p.x == 2.0 && p.y == 5.0));
        assert_eq!(simplified.first().unwrap().x, 0.0);
        assert_eq!(simplified.last().unwrap().x, 4.0);
    }
}

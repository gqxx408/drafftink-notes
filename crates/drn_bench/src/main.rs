//! M4 验收基准：与 M2 的 CPU 平滑路径对比，确认 compute 路径的实际收益（或诚实记录无收益）。

use drn_core::compute::ComputeSmoothing;
use drn_core::format::Point;
use drn_core::stroke::{InputPoint, StrokeEngine};
use drn_core::{simplify, OneEuroFilter};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn sample_points(n: usize) -> Vec<Point> {
    (0..n)
        .map(|i| Point {
            x: (i as f32 * 0.125) + ((i % 13) as f32 - 6.0) * 0.2,
            y: ((i * 37) % 251) as f32 * 0.125,
            pressure: ((i % 65535) as f32) / 65535.0,
        })
        .collect()
}

fn cpu_smooth(points: &[Point]) -> Vec<Point> {
    let mut filter = OneEuroFilter::default();
    let mut out = Vec::with_capacity(points.len());
    for (i, p) in points.iter().enumerate() {
        let (x, y) = filter.filter(p.x, p.y, i as u64 * 16);
        out.push(Point {
            x,
            y,
            pressure: p.pressure,
        });
    }
    out
}

fn time<F: FnOnce() -> T, T>(f: F) -> (Duration, T) {
    let start = Instant::now();
    let value = f();
    (start.elapsed(), value)
}

fn main() {
    const N: usize = 100_000;
    const DP_EPSILON: f32 = 0.5;
    let raw = sample_points(N);

    // CPU 路径（M2）
    let (cpu_time, cpu_points) = time(|| cpu_smooth(&raw));
    let (cpu_dp_time, cpu_simple) = time(|| simplify(&cpu_points, DP_EPSILON));

    // GPU 路径（M4）
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::default());
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
        .expect("没有可用 GPU 适配器");
    let info = adapter.get_info();
    let (device, queue) = pollster::block_on(adapter.request_device(
        &wgpu::DeviceDescriptor {
            label: None,
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
        },
        None,
    ))
    .expect("无法创建设备");
    let device = Arc::new(device);
    let queue = Arc::new(queue);
    let compute = ComputeSmoothing::new(device.clone(), queue.clone());

    // 预热：把 shader 编译与首次分配的开销排除在计时外。
    let _ = compute.smooth(&raw[..1024]);
    let (gpu_time, gpu_points) = time(|| compute.smooth(&raw).expect("compute 平滑失败"));
    let (gpu_dp_time, gpu_simple) = time(|| simplify(&gpu_points, DP_EPSILON));

    println!("后端: {:?} / {}", info.backend, info.name);
    println!("点数: {N}，DP epsilon: {DP_EPSILON}");
    println!("------------------------------------------------------------");
    println!("CPU  One Euro 平滑     : {cpu_time:?}");
    println!("GPU  compute 5点平均   : {gpu_time:?}");
    println!("CPU  DP（CPU 输出）    : {cpu_dp_time:?}  剩余 {} 点", cpu_simple.len());
    println!("CPU  DP（GPU 输出）    : {gpu_dp_time:?}  剩余 {} 点", gpu_simple.len());
    println!("------------------------------------------------------------");
    let ratio = cpu_time.as_secs_f64() / gpu_time.as_secs_f64().max(1e-9);
    if ratio > 1.0 {
        println!("compute 平滑比 CPU 快 {ratio:.2}x");
    } else {
        println!("compute 平滑比 CPU 慢 {:.2}x（含 GPU→CPU 回读；小笔画不划算，按 ADR-005 可退回 CPU）", 1.0 / ratio);
    }

    // M7：大画布视口裁剪。2000 笔 × 50 点，铺在 50×40 个 tile 上。
    let mut engine = StrokeEngine::new();
    for stroke in 0..2000 {
        let ox = (stroke % 50) as f32 * 2048.0;
        let oy = (stroke / 50) as f32 * 2048.0;
        engine.begin_stroke(0xff3366ff, 8.0);
        for i in 0..50 {
            engine.add_point(InputPoint {
                x: ox + i as f32 * 2.0,
                y: oy + ((i * 7) % 23) as f32,
                pressure: 0.5,
                timestamp_ms: i as u64 * 16,
            });
        }
        engine.end_stroke();
    }
    let (full_time, full_geometry) = time(|| {
        let g = engine.build_geometry();
        std::hint::black_box(g);
        engine.build_geometry()
    });
    let (culled_time, culled_geometry) = time(|| {
        let g = engine.build_geometry_in_bounds(20_000.0, 20_000.0, 22_000.0, 22_000.0);
        std::hint::black_box(&g);
        g
    });
    println!("------------------------------------------------------------");
    println!("M7 大画布：2000 笔 / 100000 点 / 50×40 tile");
    println!("全量几何     : {full_time:?}  顶点 {}", full_geometry.vertices.len());
    println!("视口裁剪几何 : {culled_time:?}  顶点 {}", culled_geometry.vertices.len());
    println!(
        "裁剪加速     : {:.1}x（顶点减少 {:.1}%）",
        full_time.as_secs_f64() / culled_time.as_secs_f64().max(1e-9),
        (1.0 - culled_geometry.vertices.len() as f64 / full_geometry.vertices.len().max(1) as f64) * 100.0
    );
}

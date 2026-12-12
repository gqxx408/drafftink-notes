//! 笔迹引擎：CPU 平滑 + 变宽三角带几何生成（M2，设计文档 §4.1 的 v1 起步路径）。
//!
//! compute shader 承担平滑是 M4 的事；这里先用 One Euro 滤波器在 CPU 上跑通管线。
//! 输出的是可直接上传 GPU 的三角形列表（含圆头端点），渲染层不需要知道笔迹语义。

use crate::format::Point;
use crate::render::Vertex;
use std::ops::Range;

const TWO_PI: f64 = std::f64::consts::TAU;
const CAP_SEGMENTS: usize = 10;

/// 一阶低通：y += alpha * (x - y)，alpha 由截止频率与时间步长算出。
#[derive(Debug, Clone)]
struct LowPass {
    value: Option<f64>,
}

impl LowPass {
    fn new() -> Self {
        Self { value: None }
    }

    fn filter(&mut self, input: f64, alpha: f64) -> f64 {
        let out = match self.value {
            Some(prev) => prev + alpha * (input - prev),
            None => input,
        };
        self.value = Some(out);
        out
    }

    fn reset(&mut self) {
        self.value = None;
    }
}

/// One Euro filter：速度越快截止频率越高，兼顾静止稳定与快速跟手。
#[derive(Debug, Clone)]
pub struct OneEuroFilter {
    min_cutoff: f64,
    beta: f64,
    d_cutoff: f64,
    x: LowPass,
    y: LowPass,
    dx: LowPass,
    dy: LowPass,
    last_time_s: Option<f64>,
}

impl Default for OneEuroFilter {
    fn default() -> Self {
        // 参数沿用 One Euro 论文常用区间；M4 之前保持 CPU 侧可调。
        Self::new(0.7, 0.004, 1.0)
    }
}

impl OneEuroFilter {
    pub fn new(min_cutoff: f64, beta: f64, d_cutoff: f64) -> Self {
        Self {
            min_cutoff,
            beta,
            d_cutoff,
            x: LowPass::new(),
            y: LowPass::new(),
            dx: LowPass::new(),
            dy: LowPass::new(),
            last_time_s: None,
        }
    }

    fn alpha(cutoff: f64, dt: f64) -> f64 {
        let tau = 1.0 / (std::f64::consts::TAU * cutoff);
        1.0 / (1.0 + tau / dt)
    }

    pub fn reset(&mut self) {
        self.x.reset();
        self.y.reset();
        self.dx.reset();
        self.dy.reset();
        self.last_time_s = None;
    }

    /// 输入世界坐标与毫秒时间戳，输出平滑后的世界坐标。
    pub fn filter(&mut self, x: f32, y: f32, timestamp_ms: u64) -> (f32, f32) {
        let now = timestamp_ms as f64 / 1000.0;
        let dt = match self.last_time_s {
            Some(prev) if now > prev => (now - prev).clamp(1e-4, 0.1),
            _ => 1.0 / 60.0,
        };
        self.last_time_s = Some(now);

        let px = self.x.value.unwrap_or(x as f64);
        let py = self.y.value.unwrap_or(y as f64);
        let raw_dx = (x as f64 - px) / dt;
        let raw_dy = (y as f64 - py) / dt;

        let edx = self.dx.filter(raw_dx, Self::alpha(self.d_cutoff, dt));
        let edy = self.dy.filter(raw_dy, Self::alpha(self.d_cutoff, dt));
        let cutoff_x = self.min_cutoff + self.beta * edx.abs();
        let cutoff_y = self.min_cutoff + self.beta * edy.abs();

        let fx = self.x.filter(x as f64, Self::alpha(cutoff_x, dt));
        let fy = self.y.filter(y as f64, Self::alpha(cutoff_y, dt));
        (fx as f32, fy as f32)
    }
}

/// 采集层送进来的点：比 `.drn` 里的 Point 多一个时间戳，One Euro 靠它算时间步长。
/// tilt / timestamp 属于采集元数据，不写进 v1 格式（见设计文档 §3.3 与记录的实现缺口）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InputPoint {
    pub x: f32,
    pub y: f32,
    pub pressure: f32,
    pub timestamp_ms: u64,
}

impl From<InputPoint> for Point {
    fn from(p: InputPoint) -> Self {
        Self {
            x: p.x,
            y: p.y,
            pressure: p.pressure,
        }
    }
}

/// 一条已完成或正在绘制的笔画（世界坐标）。
#[derive(Debug, Clone, PartialEq)]
pub struct RenderStroke {
    pub color: u32,
    pub base_width: f32,
    pub points: Vec<Point>,
}

impl RenderStroke {
    fn radius_at(&self, index: usize) -> f32 {
        let pressure = self.points[index].pressure.clamp(0.0, 1.0);
        // 设计文档 §3.3：pressure=0 时仍保留 25% 宽度，笔画不消失。
        self.base_width * (0.25 + 0.75 * pressure) * 0.5
    }
}

/// 上传 GPU 的几何：顶点数组 + 每条笔画在数组中的范围。
#[derive(Debug, Clone, Default)]
pub struct Geometry {
    pub vertices: Vec<Vertex>,
    pub ranges: Vec<Range<u32>>,
}

#[derive(Debug)]
pub struct StrokeEngine {
    committed: Vec<RenderStroke>,
    current: Option<RenderStroke>,
    redo_stack: Vec<RenderStroke>,
    smoother: OneEuroFilter,
    pressure: f64,
    /// 已完成笔画的几何缓存：绘制时只重建正在写的那一笔，避免每帧 O(全部点) 重算。
    committed_geometry: Geometry,
    geometry_dirty: bool,
    /// 折叠区域（世界坐标矩形）：中心落在区域内的笔画不参与渲染。
    hidden_regions: Vec<(f32, f32, f32, f32)>,
}

impl Default for StrokeEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl StrokeEngine {
    pub fn new() -> Self {
        Self {
            committed: Vec::new(),
            current: None,
            redo_stack: Vec::new(),
            smoother: OneEuroFilter::default(),
            pressure: 0.5,
            committed_geometry: Geometry::default(),
            geometry_dirty: true,
            hidden_regions: Vec::new(),
        }
    }

    pub fn is_drawing(&self) -> bool {
        self.current.is_some()
    }

    pub fn strokes(&self) -> &[RenderStroke] {
        &self.committed
    }

    pub fn begin_stroke(&mut self, color: u32, base_width: f32) {
        if self.current.is_some() {
            self.end_stroke();
        }
        self.smoother.reset();
        self.pressure = 0.5;
        self.current = Some(RenderStroke {
            color,
            base_width,
            points: Vec::new(),
        });
    }

    pub fn add_point(&mut self, raw: InputPoint) {
        let Some(stroke) = self.current.as_mut() else {
            return;
        };
        let (x, y) = self.smoother.filter(raw.x, raw.y, raw.timestamp_ms);
        let pressure = if stroke.points.is_empty() {
            raw.pressure as f64
        } else {
            self.pressure + 0.5 * (raw.pressure as f64 - self.pressure)
        };
        self.pressure = pressure.clamp(0.0, 1.0);
        stroke.points.push(Point {
            x,
            y,
            pressure: self.pressure as f32,
        });
    }

    pub fn end_stroke(&mut self) {
        if let Some(stroke) = self.current.take() {
            if !stroke.points.is_empty() {
                self.committed.push(stroke);
                self.redo_stack.clear();
                self.geometry_dirty = true;
            }
        }
    }

    pub fn undo(&mut self) -> bool {
        if self.current.is_some() {
            self.end_stroke();
        }
        match self.committed.pop() {
            Some(stroke) => {
                self.redo_stack.push(stroke);
                self.geometry_dirty = true;
                true
            }
            None => false,
        }
    }

    pub fn redo(&mut self) -> bool {
        match self.redo_stack.pop() {
            Some(stroke) => {
                self.committed.push(stroke);
                self.geometry_dirty = true;
                true
            }
            None => false,
        }
    }

    /// M4：用 compute 平滑 + Douglas-Peucker 简化后的点替换最后一笔（提交后调用）。
    pub fn replace_last_points(&mut self, points: Vec<Point>) -> bool {
        if points.is_empty() {
            return false;
        }
        match self.committed.last_mut() {
            Some(stroke) => {
                stroke.points = points;
                self.geometry_dirty = true;
                true
            }
            None => false,
        }
    }

    pub fn clear(&mut self) {
        self.current = None;
        self.committed.clear();
        self.redo_stack.clear();
        self.smoother.reset();
        self.geometry_dirty = true;
    }

    /// §6.6 区域折叠：设置折叠区域（世界坐标矩形），落在区域内的笔画不渲染。
    pub fn set_hidden_regions(&mut self, regions: Vec<(f32, f32, f32, f32)>) {
        if self.hidden_regions == regions {
            return;
        }
        self.hidden_regions = regions;
        self.geometry_dirty = true;
    }

    /// 笔画包围盒中心是否落在任一折叠区域内。
    fn stroke_hidden(&self, stroke: &RenderStroke) -> bool {
        if self.hidden_regions.is_empty() {
            return false;
        }
        let Some(first) = stroke.points.first() else {
            return false;
        };
        let (mut min_x, mut min_y) = (first.x, first.y);
        let (mut max_x, mut max_y) = (first.x, first.y);
        for p in &stroke.points {
            min_x = min_x.min(p.x);
            min_y = min_y.min(p.y);
            max_x = max_x.max(p.x);
            max_y = max_y.max(p.y);
        }
        let cx = (min_x + max_x) / 2.0;
        let cy = (min_y + max_y) / 2.0;
        self.hidden_regions
            .iter()
            .any(|(x0, y0, x1, y1)| cx >= *x0 && cx <= *x1 && cy >= *y0 && cy <= *y1)
    }

    /// 生成三角形列表。已完成笔画缓存复用，只重算正在写的那一笔；当前笔画最后绘制（z 顺序最上）。
    pub fn build_geometry(&mut self) -> Geometry {
        if self.geometry_dirty {
            let mut committed = Geometry::default();
            for stroke in &self.committed {
                if self.stroke_hidden(stroke) {
                    continue;
                }
                append_stroke(&mut committed, stroke);
            }
            self.committed_geometry = committed;
            self.geometry_dirty = false;
        }

        let mut geometry = self.committed_geometry.clone();
        if let Some(current) = &self.current {
            append_stroke(&mut geometry, current);
        }
        geometry
    }

    /// §4.3 / M7：只生成与视口世界矩形相交的笔画几何。
    pub fn build_geometry_in_bounds(
        &self,
        min_x: f32,
        min_y: f32,
        max_x: f32,
        max_y: f32,
    ) -> Geometry {
        let mut geometry = Geometry::default();
        for stroke in &self.committed {
            if self.stroke_hidden(stroke) {
                continue;
            }
            if stroke_intersects(stroke, min_x, min_y, max_x, max_y) {
                append_stroke(&mut geometry, stroke);
            }
        }
        if let Some(current) = &self.current {
            if stroke_intersects(current, min_x, min_y, max_x, max_y) {
                append_stroke(&mut geometry, current);
            }
        }
        geometry
    }
}

fn stroke_intersects(
    stroke: &RenderStroke,
    min_x: f32,
    min_y: f32,
    max_x: f32,
    max_y: f32,
) -> bool {
    stroke.points.iter().any(|p| {
        p.x >= min_x && p.x <= max_x && p.y >= min_y && p.y <= max_y
    })
}

fn color_f32(color: u32) -> [f32; 4] {
    [
        ((color >> 24) & 0xff) as f32 / 255.0,
        ((color >> 16) & 0xff) as f32 / 255.0,
        ((color >> 8) & 0xff) as f32 / 255.0,
        (color & 0xff) as f32 / 255.0,
    ]
}

fn vertex(vertices: &mut Vec<Vertex>, position: [f32; 2], color: &[f32; 4]) {
    vertices.push(Vertex { position, color: *color });
}

fn triangle(
    vertices: &mut Vec<Vertex>,
    a: [f32; 2],
    b: [f32; 2],
    c: [f32; 2],
    color: &[f32; 4],
) {
    vertex(vertices, a, color);
    vertex(vertices, b, color);
    vertex(vertices, c, color);
}

/// 画一段圆弧扇形（圆头端点）。angles 为绝对弧度区间。
fn fan(
    vertices: &mut Vec<Vertex>,
    center: [f32; 2],
    radius: f32,
    from: f64,
    to: f64,
    color: &[f32; 4],
) {
    for k in 0..CAP_SEGMENTS {
        let a0 = from + (to - from) * (k as f64 / CAP_SEGMENTS as f64);
        let a1 = from + (to - from) * ((k + 1) as f64 / CAP_SEGMENTS as f64);
        triangle(
            vertices,
            center,
            [center[0] + radius * a0.cos() as f32, center[1] + radius * a0.sin() as f32],
            [center[0] + radius * a1.cos() as f32, center[1] + radius * a1.sin() as f32],
            color,
        );
    }
}

fn append_stroke(geometry: &mut Geometry, stroke: &RenderStroke) {
    if stroke.points.is_empty() {
        return;
    }
    let start = geometry.vertices.len() as u32;
    emit_stroke(&mut geometry.vertices, stroke);
    let count = geometry.vertices.len() as u32 - start;
    if count > 0 {
        geometry.ranges.push(start..start + count);
    }
}

fn emit_stroke(vertices: &mut Vec<Vertex>, stroke: &RenderStroke) {
    let color = color_f32(stroke.color);
    let points = &stroke.points;
    let n = points.len();
    if n == 1 {
        let p = points[0];
        fan(
            vertices,
            [p.x, p.y],
            stroke.radius_at(0),
            0.0,
            TWO_PI,
            &color,
        );
        return;
    }

    // 切线用前后点中心差分，端点用单侧差分；法线取切线逆时针 90°。
    let mut tangents = Vec::with_capacity(n);
    for i in 0..n {
        let (dx, dy) = if i == 0 {
            (points[1].x - points[0].x, points[1].y - points[0].y)
        } else if i == n - 1 {
            (points[n - 1].x - points[n - 2].x, points[n - 1].y - points[n - 2].y)
        } else {
            (points[i + 1].x - points[i - 1].x, points[i + 1].y - points[i - 1].y)
        };
        let len = (dx * dx + dy * dy).sqrt();
        tangents.push(if len > 1e-6 {
            (dx / len, dy / len)
        } else {
            (1.0, 0.0)
        });
    }
    let normals: Vec<(f32, f32)> = tangents.iter().map(|(tx, ty)| (-*ty, *tx)).collect();

    // 变宽三角带：每条线段拆成两个三角形（TriangleList，禁用背面剔除）。
    for i in 0..n - 1 {
        let (p0, p1) = (&points[i], &points[i + 1]);
        let (r0, r1) = (stroke.radius_at(i), stroke.radius_at(i + 1));
        let (n0, n1) = (normals[i], normals[i + 1]);
        let a = [p0.x + n0.0 * r0, p0.y + n0.1 * r0];
        let b = [p0.x - n0.0 * r0, p0.y - n0.1 * r0];
        let c = [p1.x + n1.0 * r1, p1.y + n1.1 * r1];
        let d = [p1.x - n1.0 * r1, p1.y - n1.1 * r1];
        triangle(vertices, a, b, c, &color);
        triangle(vertices, b, d, c, &color);
    }

    // 起点圆头：从 +normal 扫到 -normal，中途经过 -tangent。
    let first = &points[0];
    let base0 = (normals[0].1 as f64).atan2(normals[0].0 as f64);
    fan(
        vertices,
        [first.x, first.y],
        stroke.radius_at(0),
        base0,
        base0 + std::f64::consts::PI,
        &color,
    );

    // 终点圆头：从 -normal 扫到 +normal，中途经过 +tangent。
    let last = &points[n - 1];
    let base1 = (normals[n - 1].1 as f64).atan2(normals[n - 1].0 as f64);
    fan(
        vertices,
        [last.x, last.y],
        stroke.radius_at(n - 1),
        base1 + std::f64::consts::PI,
        base1 + TWO_PI,
        &color,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(x: f32, y: f32, pressure: f32, t_ms: u64) -> InputPoint {
        InputPoint { x, y, pressure, timestamp_ms: t_ms }
    }


    #[test]
    fn one_euro_filters_jitter_and_tracks_motion() {
        // 静止目标 + 交替抖动：平滑后的偏差必须明显小于原始 ±1.5 抖动。
        let mut filter = OneEuroFilter::default();
        let mut max_error = 0.0f32;
        for i in 1..=60u64 {
            let jitter = if i % 2 == 0 { 1.5 } else { -1.5 };
            let (x, _) = filter.filter(100.0 + jitter, 0.0, i * 16);
            if i > 5 {
                // 首点没有历史值，必然等于原始输入；跳过预热期。
                max_error = max_error.max((x - 100.0).abs());
            }
        }
        assert!(max_error < 1.0, "平滑后误差应小于 1.0，实际 {max_error}");

        // 匀速运动：One Euro 随速度提高截止频率，最终输出应跟得上（允许少量滞后）。
        let mut filter = OneEuroFilter::default();
        let mut last = 0.0f32;
        for i in 1..=60u64 {
            let truth = i as f32 * 0.5;
            let (x, _) = filter.filter(truth, 0.0, i * 16);
            last = x;
        }
        assert!((last - 30.0).abs() < 5.0, "匀速运动跟踪滞后过大：{last}");
    }

    #[test]
    fn engine_lifecycle_and_undo_redo() {
        let mut engine = StrokeEngine::new();
        engine.begin_stroke(0xff00ff00, 4.0);
        engine.add_point(point(0.0, 0.0, 0.5, 0));
        engine.add_point(point(1.0, 0.0, 0.5, 16));
        engine.end_stroke();
        assert_eq!(engine.strokes().len(), 1);
        assert_eq!(engine.strokes()[0].points.len(), 2);

        assert!(engine.undo());
        assert!(engine.strokes().is_empty());
        assert!(engine.redo());
        assert_eq!(engine.strokes().len(), 1);

        engine.clear();
        assert!(engine.strokes().is_empty());
        assert!(!engine.undo());
    }

    fn geometry_for_pressure(pressure: f32) -> Geometry {
        let mut engine = StrokeEngine::new();
        engine.begin_stroke(0xff0000ff, 8.0);
        engine.add_point(point(0.0, 0.0, pressure, 0));
        engine.add_point(point(10.0, 0.0, pressure, 16));
        engine.end_stroke();
        engine.build_geometry()
    }

    fn max_abs_y(geometry: &Geometry) -> f32 {
        geometry
            .vertices
            .iter()
            .map(|v| v.position[1].abs())
            .fold(0.0f32, f32::max)
    }

    #[test]
    fn hidden_regions_hide_strokes_by_center() {
        let mut engine = StrokeEngine::new();
        engine.begin_stroke(0xff0000ff, 8.0);
        for i in 0..8 {
            engine.add_point(point(10.0 + i as f32, 10.0, 0.5, i as u64 * 16));
        }
        engine.end_stroke();
        assert_eq!(engine.build_geometry().ranges.len(), 1);

        engine.set_hidden_regions(vec![(0.0, 0.0, 20.0, 20.0)]);
        assert!(engine.build_geometry().ranges.is_empty());
        assert!(
            engine
                .build_geometry_in_bounds(0.0, 0.0, 100.0, 100.0)
                .ranges
                .is_empty()
        );
    }

    #[test]
    fn geometry_has_caps_and_pressure_changes_width() {
        assert!(StrokeEngine::new().build_geometry().vertices.is_empty());

        let thin = geometry_for_pressure(0.0);
        // 1 段 = 6 顶点；两端圆头各 10 三角形 = 60 顶点。
        assert_eq!(thin.vertices.len(), 66);
        assert_eq!(thin.ranges.len(), 1);

        let thick = geometry_for_pressure(1.0);
        let thin_y = max_abs_y(&thin);
        let thick_y = max_abs_y(&thick);
        assert!(
            thick_y > thin_y * 2.0,
            "高压感应明显更宽：thin={thin_y}, thick={thick_y}"
        );
    }
}

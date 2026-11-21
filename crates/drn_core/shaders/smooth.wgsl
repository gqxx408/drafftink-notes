// M4：笔迹预处理第一步。每个 invocation 独立算一个点的 5 点移动平均，
// 压感一起平滑。Douglas-Peucker 需要相邻点关系，仍在 CPU 侧做（见 compute.rs）。

struct GpuPoint {
    x: f32,
    y: f32,
    pressure: f32,
    pad: f32,
};

@group(0) @binding(0) var<storage, read> input: array<GpuPoint>;
@group(0) @binding(1) var<storage, read_write> output: array<GpuPoint>;

@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = i32(gid.x);
    let len = i32(arrayLength(&input));
    if (i >= len) {
        return;
    }

    var sum_x = 0.0;
    var sum_y = 0.0;
    var sum_p = 0.0;
    var count = 0.0;
    var k = i - 2;
    loop {
        if (k > i + 2) { break; }
        if (k >= 0 && k < len) {
            let p = input[u32(k)];
            sum_x += p.x;
            sum_y += p.y;
            sum_p += p.pressure;
            count += 1.0;
        }
        k = k + 1;
    }

    var out: GpuPoint;
    out.x = sum_x / count;
    out.y = sum_y / count;
    out.pressure = sum_p / count;
    out.pad = 0.0;
    output[u32(i)] = out;
}

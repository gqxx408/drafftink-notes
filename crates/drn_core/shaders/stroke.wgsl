// M2：世界坐标 -> 视口 -> NDC。压感已经烘进顶点（变宽三角带），此处只做变换。

struct Uniforms {
    view: vec4<f32>,     // xy = 视口左上角世界坐标，z = 缩放
    viewport: vec4<f32>, // xy = 视口像素尺寸
};

@group(0) @binding(0) var<uniform> uniforms: Uniforms;

struct VertexInput {
    @location(0) position: vec2<f32>,
    @location(1) color: vec4<f32>,
};

struct VertexOutput {
    @builtin(position) clip: vec4<f32>,
    @location(0) color: vec4<f32>,
};

@vertex
fn vs_main(input: VertexInput) -> VertexOutput {
    let screen = (input.position - uniforms.view.xy) * uniforms.view.z;
    let ndc = vec2<f32>(
        screen.x / (uniforms.viewport.x * 0.5) - 1.0,
        1.0 - screen.y / (uniforms.viewport.y * 0.5),
    );
    var output: VertexOutput;
    output.clip = vec4<f32>(ndc, 0.0, 1.0);
    output.color = input.color;
    return output;
}

@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    return input.color;
}

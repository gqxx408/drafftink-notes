// M5 批注：图片先画到 wgpu，再由 stroke pipeline 在其上画线。
// 视口变换与 stroke.wgsl 完全一致，保证坐标对齐。

struct Uniforms {
    view: vec4<f32>,
    viewport: vec4<f32>,
};

@group(0) @binding(0) var<uniform> uniforms: Uniforms;
@group(0) @binding(1) var image_texture: texture_2d<f32>;
@group(0) @binding(2) var image_sampler: sampler;

struct VertexInput {
    @location(0) position: vec2<f32>,
    @location(1) uv: vec2<f32>,
};

struct VertexOutput {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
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
    output.uv = input.uv;
    return output;
}

@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    return textureSample(image_texture, image_sampler, input.uv);
}

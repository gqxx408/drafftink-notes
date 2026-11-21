//! M2 验收窗口：鼠标左键画线，滚轮 / 数字键 1-9 调压力（验证变宽），
//! C 清空，Z 撤销，Y 重做。触摸事件优先使用系统 force（有压感笔时生效）。
//!
//! 这里只是验证壳，不是 M3 的 Tauri 桌面壳；winit 依赖只出现在本 crate。

use drn_core::{render::Renderer, stroke::InputPoint, StrokeEngine, Viewport};
use std::sync::Arc;
use std::time::Instant;
use winit::{
    dpi::PhysicalSize,
    event::{ElementState, Event, KeyEvent, MouseButton, MouseScrollDelta, TouchPhase, WindowEvent},
    event_loop::EventLoop,
    keyboard::Key,
    window::WindowBuilder,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let event_loop = EventLoop::new()?;
    // Arc<Window> 同时满足 raw-window-handle 的 HasWindowHandle / HasDisplayHandle，
    // 让 Surface<'static> 能持有窗口句柄，而事件闭包也能安全捕获同一个窗口。
    let window = Arc::new(
        WindowBuilder::new()
            .with_title("DRN M2 — 画线中")
            .with_inner_size(PhysicalSize::new(1280, 800))
            .build(&event_loop)?,
    );

    let size = window.inner_size();
    let mut renderer = pollster::block_on(Renderer::new(
        window.clone(),
        size.width,
        size.height,
    ))?;
    eprintln!("GPU 后端: {}", renderer.adapter_name());

    let started = Instant::now();
    let mut engine = StrokeEngine::new();
    let viewport = Viewport::default();
    let mut pressure = 0.5f32;
    let mut drawing = false;
    let mut last_cursor: Option<(f32, f32)> = None;

    let update_title = |window: &winit::window::Window, pressure: f32| {
        window.set_title(&format!(
            "DRN M2 — 压力 {pressure:.2} | 左键画线 | 滚轮/1-9 调压 | C 清空 | Z 撤销 | Y 重做"
        ));
    };
    update_title(&window, pressure);

    event_loop.run(move |event, target| {
        let timestamp_ms = started.elapsed().as_millis() as u64;

        match event {
            Event::WindowEvent { event, window_id } if window_id == window.id() => {
                match event {
                    WindowEvent::CloseRequested => target.exit(),

                    WindowEvent::Resized(size) => {
                        renderer.resize(size.width, size.height);
                        window.request_redraw();
                    }

                    WindowEvent::RedrawRequested => {
                        let geometry = engine.build_geometry();
                        if let Err(e) = renderer.render(&geometry, viewport) {
                            eprintln!("渲染失败: {e}");
                        }
                    }

                    WindowEvent::CursorMoved { position, .. } => {
                        let (sx, sy) = (position.x as f32, position.y as f32);
                        last_cursor = Some((sx, sy));
                        if drawing {
                            let (wx, wy) = viewport.screen_to_world(sx, sy);
                            engine.add_point(InputPoint {
                                x: wx,
                                y: wy,
                                pressure,
                                timestamp_ms,
                            });
                        }
                    }

                    WindowEvent::MouseInput {
                        state,
                        button: MouseButton::Left,
                        ..
                    } => match state {
                        ElementState::Pressed => {
                            drawing = true;
                            engine.begin_stroke(0xff3366ff, 10.0);
                            if let Some((sx, sy)) = last_cursor {
                                let (wx, wy) = viewport.screen_to_world(sx, sy);
                                engine.add_point(InputPoint {
                                    x: wx,
                                    y: wy,
                                    pressure,
                                    timestamp_ms,
                                });
                            }
                        }
                        ElementState::Released => {
                            if drawing {
                                engine.end_stroke();
                                drawing = false;
                            }
                        }
                    },

                    // 鼠标没有真实压感：滚轮只作为 M2 的调试输入，验证宽度映射。
                    WindowEvent::MouseWheel { delta, .. } => {
                        let delta_y = match delta {
                            MouseScrollDelta::LineDelta(_, y) => y * 0.05,
                            MouseScrollDelta::PixelDelta(p) => p.y as f32 * 0.005,
                        };
                        pressure = (pressure + delta_y).clamp(0.05, 1.0);
                        update_title(&window, pressure);
                    }

                    WindowEvent::KeyboardInput {
                        event:
                            KeyEvent {
                                logical_key,
                                state: ElementState::Pressed,
                                ..
                            },
                        ..
                    } => match &logical_key {
                        Key::Character(c) if ("1"..="9").contains(&c.as_str()) => {
                            pressure = c.parse::<u32>().unwrap_or(5) as f32 / 10.0;
                            update_title(&window, pressure);
                        }
                        Key::Character(c) if c.eq_ignore_ascii_case("c") => {
                            engine.clear();
                            drawing = false;
                        }
                        Key::Character(c) if c.eq_ignore_ascii_case("z") => {
                            engine.undo();
                            drawing = false;
                        }
                        Key::Character(c) if c.eq_ignore_ascii_case("y") => {
                            engine.redo();
                            drawing = false;
                        }
                        _ => {}
                    },

                    WindowEvent::Touch(touch) => {
                        let force = touch.force.map(|f| f.normalized() as f32).unwrap_or(pressure);
                        let (wx, wy) = viewport.screen_to_world(
                            touch.location.x as f32,
                            touch.location.y as f32,
                        );
                        match touch.phase {
                            TouchPhase::Started => {
                                engine.begin_stroke(0xff3366ff, 10.0);
                                drawing = true;
                                engine.add_point(InputPoint {
                                    x: wx,
                                    y: wy,
                                    pressure: force,
                                    timestamp_ms,
                                });
                            }
                            TouchPhase::Moved => engine.add_point(InputPoint {
                                x: wx,
                                y: wy,
                                pressure: force,
                                timestamp_ms,
                            }),
                            TouchPhase::Ended | TouchPhase::Cancelled => {
                                if drawing {
                                    engine.end_stroke();
                                    drawing = false;
                                }
                            }
                        }
                    }

                    _ => {}
                }
            }

            // winit 0.29：重绘请求在 AboutToWait 阶段统一投递。
            Event::AboutToWait => window.request_redraw(),

            _ => {}
        }
    })?;
    Ok(())
}

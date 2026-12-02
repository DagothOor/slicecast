//! Интерактивный просмотрщик: окно, орбита мышью, drag & drop файлов и папок.
//! Устройство создаётся один раз; кадр считается в текстуру окна без readback.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use winit::application::ApplicationHandler;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::keyboard::{Key, NamedKey};
use winit::window::{Window, WindowId};

use crate::gpu::{self, Gpu, PackedLayers};
use crate::layers;
use crate::Layer;

/// Лог в файл: в GUI-режиме консоли нет, падения иначе не видны.
pub fn log_line(msg: &str) {
    use std::io::Write;
    let path = std::env::temp_dir().join("slicecast-viewer.log");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{msg}");
    }
}

pub struct Cam {
    pub azim: f32,
    pub elev: f32,
    pub zoom: f32,
}

pub struct Opts {
    pub cam: Cam,
    pub ao: f32,
    pub ao_radius: f32,
    pub ambient: f32,
    pub lights: Vec<([f32; 3], [f32; 3], f32, f32)>,
    pub pixel: f32,
    pub layer_h: f32,
}

/// Всё, что относится к загруженной модели.
struct Scene {
    name: String,
    packed: PackedLayers,
    center: [f32; 3],
    diag: f32,
    x0: i32,
    y0: i32,
    nx: i32,
    ny: i32,
    pixel: f32,
    layer_h: f32,
}

impl Scene {
    /// Сцена из битовой упаковки: байтовые маски не нужны вовсе.
    fn from_packed(name: String, p: layers::Packed, pixel: f32, layer_h: f32) -> Scene {
        let px = pixel * p.factor as f32;
        let lh = layer_h * p.step as f32;
        let dx = p.nx as f32 * px;
        let dy = p.ny as f32 * px;
        let dz = p.nz as f32 * lh;
        let center = [
            (p.x0 as f32 + p.nx as f32 * 0.5) * px,
            (p.y0 as f32 + p.ny as f32 * 0.5) * px,
            if p.nz > 0 { dz * 0.5 } else { 0.0 },
        ];
        Scene {
            name,
            packed: PackedLayers { words: p.words, rects: p.rects, offs: p.offs, nz: p.nz },
            center,
            diag: (dx * dx + dy * dy + dz * dz).sqrt().max(1.0),
            x0: p.x0,
            y0: p.y0,
            nx: p.nx,
            ny: p.ny,
            pixel: px,
            layer_h: lh,
        }
    }

    #[allow(dead_code)]
    fn from_layers(name: String, l: &[Option<Layer>], pixel: f32, layer_h: f32) -> Scene {
        let mut bb = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
        for l in l.iter().flatten() {
            bb.0 = bb.0.min(l.ox);
            bb.1 = bb.1.min(l.oy);
            bb.2 = bb.2.max(l.ox + l.w as i32);
            bb.3 = bb.3.max(l.oy + l.h as i32);
        }
        if bb.2 <= bb.0 {
            bb = (0, 0, 1, 1);
        }
        let dx = (bb.2 - bb.0) as f32 * pixel;
        let dy = (bb.3 - bb.1) as f32 * pixel;
        let dz = l.len() as f32 * layer_h;
        Scene {
            name,
            packed: gpu::pack_layers(l),
            center: [
                (bb.0 + bb.2) as f32 * 0.5 * pixel,
                (bb.1 + bb.3) as f32 * 0.5 * pixel,
                dz * 0.5,
            ],
            diag: (dx * dx + dy * dy + dz * dz).sqrt(),
            x0: bb.0,
            y0: bb.1,
            nx: bb.2 - bb.0,
            ny: bb.3 - bb.1,
            pixel,
            layer_h,
        }
    }
}

struct App {
    gpu: Gpu,
    opts: Opts,
    scene: Option<Scene>,
    win: Option<Arc<Window>>,
    surface: Option<wgpu::Surface<'static>>,
    conf: Option<wgpu::SurfaceConfiguration>,
    fb: Option<gpu::Frame>,
    blit_bind: Option<wgpu::BindGroup>,
    blit: Option<wgpu::RenderPipeline>,
    fmt: wgpu::TextureFormat,
    last_mouse: Option<(f64, f64)>,
    dragging: bool,
    /// Фоновая догрузка полного разрешения: сначала показываем грубую версию.
    pending: Option<std::sync::mpsc::Receiver<Result<layers::Packed, String>>>,
    pending_name: String,
    /// Путь, который надо открыть сразу после создания окна.
    pending_start: Option<PathBuf>,
    /// Счётчик кадров накопления и ключ состояния камеры.
    taa_n: u32,
    taa_key: Option<(i32, i32, i32, i32, i32)>,
}

impl App {
    fn rebuild(&mut self) {
        let Some(win) = self.win.as_ref() else { return };
        let size = win.inner_size();
        let (w, h) = (size.width.max(1), size.height.max(1));
        let g = &self.gpu;
        let conf = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: self.fmt,
            width: w,
            height: h,
            present_mode: wgpu::PresentMode::AutoVsync,
            alpha_mode: wgpu::CompositeAlphaMode::Auto,
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
        };
        self.surface.as_ref().unwrap().configure(&g.device, &conf);
        self.conf = Some(conf);

        match &self.scene {
            Some(sc) => {
                let fb = g.frame(&sc.packed, w, h);
                self.blit_bind = Some(g.blit_bind(&fb.view));
                self.fb = Some(fb);
            }
            None => {
                self.fb = None;
                self.blit_bind = None;
            }
        }
        self.blit.get_or_insert_with(|| self.gpu.blit_pipeline(self.fmt));
        win.request_redraw();
    }

    /// Загрузить файл или папку: сначала грубая версия (быстро), потом полная в фоне.
    fn load(&mut self, path: &Path) {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path.to_string_lossy().to_string());
        if let Some(w) = &self.win {
            w.set_title(&format!("slicecast — {name} (загрузка...)"));
        }
        self.pending = None;

        let native = path.is_file() && crate::anycubic::sniff(path);
        // каталог слоёв: файл не-Anycubic сначала извлекаем через UVtools
        let dir: Option<PathBuf> = if native {
            None
        } else if path.is_dir() {
            Some(path.to_path_buf())
        } else {
            match layers::extract_sliced(path) {
                Ok(d) => Some(d),
                Err(e) => {
                    log_line(&format!("{name}: {e}"));
                    if let Some(win) = &self.win {
                        win.set_title(&format!("slicecast — {name}: {e}"));
                    }
                    return;
                }
            }
        };

        let count = if native {
            crate::anycubic::layer_count(path).unwrap_or(500)
        } else {
            dir.as_ref()
                .and_then(|d| crate::find_layers(d).ok().map(|f| f.len()))
                .unwrap_or(500)
        };
        let (step, factor) = coarse_params(count);

        let t0 = std::time::Instant::now();
        let coarse = if native {
            crate::anycubic::pack(path, step, factor)
        } else {
            layers::pack_scaled(dir.as_ref().unwrap(), factor, 1600)
        };
        let pixel = self.opts.pixel;
        let layer_h = self.opts.layer_h;
        match coarse {
            Ok(packed) => {
                log_line(&format!(
                    "{name}: грубая версия за {:.1} с ({} слоёв, шаг {}, ÷{})",
                    t0.elapsed().as_secs_f32(),
                    packed.rects.len(),
                    packed.step,
                    packed.factor
                ));
                self.scene = Some(Scene::from_packed(name.clone(), packed, pixel, layer_h));
                self.rebuild();
                if let Some(win) = &self.win {
                    win.set_title(&format!("slicecast — {name} (догружаю полное разрешение...)"));
                }
            }
            Err(e) => {
                log_line(&format!("{name}: {e}"));
                if let Some(win) = &self.win {
                    win.set_title(&format!("slicecast — {name}: {e}"));
                }
                return;
            }
        }

        // фон: полное разрешение (или ÷2, если разреженный стек не влезает в память)
        let factor_full = if count > 1200 { 2 } else { 1 };
        let (tx, rx) = std::sync::mpsc::channel();
        self.pending = Some(rx);
        self.pending_name = name.clone();
        let path_owned = dir.clone().unwrap_or_else(|| path.to_path_buf());
        let is_native = native;
        std::thread::spawn(move || {
            let t0 = std::time::Instant::now();
            let res = if is_native {
                crate::anycubic::pack(&path_owned, 1, factor_full)
            } else {
                layers::pack_scaled(&path_owned, factor_full, usize::MAX)
            };
            if let Ok(p) = &res {
                crate::note!(
                    "full: {:.1} s, {} layers, ÷{}, {:.1} MB",
                    t0.elapsed().as_secs_f32(),
                    p.rects.len(),
                    p.factor,
                    p.words.len() as f32 * 4.0 / 1e6
                );
            }
            let _ = tx.send(res);
        });
        if let Some(win) = &self.win {
            win.request_redraw();
        }
    }

    fn poll_pending(&mut self) {
        let Some(rx) = &self.pending else { return };
        let got = match rx.try_recv() {
            Ok(v) => Some(v),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(Err("фоновая загрузка прервана".to_string())),
        };
        match got {
            None => {
                // пока грузится — просим перерисовку, чтобы поймать результат
                if let Some(win) = &self.win {
                    win.request_redraw();
                }
            }
            Some(Ok(packed)) => {
                self.pending = None;
                let name = self.pending_name.clone();
                let sc = Scene::from_packed(name.clone(), packed, self.opts.pixel, self.opts.layer_h);
                log_line(&format!("полное разрешение готово: {name}"));
                self.scene = Some(sc);
                self.rebuild();
                if let Some(win) = &self.win {
                    win.set_title(&format!("slicecast — {name} · ЛКМ орбита, колесо зум, Esc выход"));
                }
            }
            Some(Err(e)) => {
                self.pending = None;
                log_line(&format!("фоновая загрузка не удалась: {e}"));
                if let Some(win) = &self.win {
                    win.set_title(&format!("slicecast — {}: {e} (показана грубая версия)", self.pending_name));
                }
            }
        }
    }

    fn draw(&mut self) {
        self.poll_pending();
        let (Some(surface), Some(conf)) = (self.surface.as_ref(), self.conf.as_ref()) else { return };
        if let Some(win) = &self.win {
            let sz = win.inner_size();
            let mismatch = match &self.fb {
                Some(fb) => sz.width != fb.width || sz.height != fb.height,
                None => false,
            };
            if mismatch {
                self.rebuild();
                return;
            }
        }
        let frame = match surface.get_current_texture() {
            Ok(f) => f,
            Err(_) => return,
        };
        let (w, h) = (conf.width, conf.height);

        if let (Some(sc), Some(fb)) = (&self.scene, &self.fb) {
            let g = &self.gpu;
            let (d, u, w_) = {
                let a = self.opts.cam.azim.to_radians();
                let e = self.opts.cam.elev.to_radians();
                let d = [e.cos() * a.cos(), e.cos() * a.sin(), e.sin()];
                let u = [-a.sin(), a.cos(), 0.0];
                let wv = [
                    d[1] * u[2] - d[2] * u[1],
                    d[2] * u[0] - d[0] * u[2],
                    d[0] * u[1] - d[1] * u[0],
                ];
                (d, u, wv)
            };
            let (key, taa) = {
                let key = (
                    (self.opts.cam.azim * 10.0) as i32,
                    (self.opts.cam.elev * 10.0) as i32,
                    (self.opts.cam.zoom * 100.0) as i32,
                    w as i32,
                    h as i32,
                );
                let reset = self.taa_key != Some(key);
                if reset {
                    self.taa_n = 0;
                } else {
                    self.taa_n += 1;
                }
                self.taa_key = Some(key);
                let n = self.taa_n;
                let jx = halton(n + 1, 2) - 0.5;
                let jy = halton(n + 1, 3) - 0.5;
                let alpha = 1.0 / (n as f32 + 1.0);
                (key, [jx, jy, alpha, if reset { 1.0 } else { 0.0 }])
            };
            let _ = key;
            let cam = gpu::GpuCam {
                center: sc.center,
                u,
                w: w_,
                d,
                step_mm: sc.diag * 1.12 / (w.min(h) as f32) * self.opts.cam.zoom,
                pixel: sc.pixel,
                layer_h: sc.layer_h,
                size: w as usize,
                x0: sc.x0,
                y0: sc.y0,
                nx: sc.nx,
                ny: sc.ny,
                ao: self.opts.ao,
                step_mult: 1.0,
                taa,
                ao_radius: self.opts.ao_radius,
                ambient: self.opts.ambient,
                debug: 0.0,
                lights: self.opts.lights.clone(),
            };
            g.draw(fb, &cam, &sc.packed);
            // пока не набрали достаточно кадров — просим перерисовку
            if self.taa_n < 31 {
                if let Some(win) = &self.win {
                    win.request_redraw();
                }
            }
        }

        let mut enc = self.gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("blit"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &frame.texture.create_view(&wgpu::TextureViewDescriptor::default()),
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color { r: 0.96, g: 0.96, b: 0.97, a: 1.0 }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            if let (Some(pipe), Some(bind)) = (&self.blit, &self.blit_bind) {
                pass.set_pipeline(pipe);
                pass.set_bind_group(0, bind, &[]);
                pass.draw(0..3, 0..1);
            }
        }
        self.gpu.queue.submit(Some(enc.finish()));
        frame.present();
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        log_line("resumed: старт");
        if self.win.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title("slicecast — перетащите сюда файл или папку со слоями")
            .with_inner_size(winit::dpi::LogicalSize::new(1100.0, 800.0));
        log_line("создаю окно");
        let win = match el.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                log_line(&format!("окно не создалось: {e}"));
                return;
            }
        };
        log_line("окно создано");
        let surface = match self.gpu.instance.create_surface(win.clone()) {
            Ok(s) => s,
            Err(e) => {
                log_line(&format!("surface не создался: {e}"));
                return;
            }
        };
        log_line("surface создан");
        let caps = surface.get_capabilities(&self.gpu.adapter);
        // шейдер пишет готовые sRGB-значения — берём НЕ-sRGB формат
        self.fmt = caps
            .formats
            .iter()
            .copied()
            .find(|f| !f.is_srgb())
            .unwrap_or(caps.formats[0]);
        if let Some(sc) = &self.scene {
            let t = format!("slicecast — {} · ЛКМ орбита, колесо зум, Esc выход", sc.name);
            if let Some(w) = &self.win {
                w.set_title(&t);
            }
        }
        self.win = Some(win);
        self.surface = Some(surface);
        self.rebuild();
        log_line("resumed: готово");
        if let Some(p) = self.pending_start.take() {
            self.load(&p);
            if let Some(w) = &self.win {
                w.request_redraw();
            }
        }
    }

    fn window_event(&mut self, el: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => el.exit(),
            WindowEvent::Resized(_) => self.rebuild(),
            WindowEvent::RedrawRequested => self.draw(),
            WindowEvent::DroppedFile(path) => {
                self.load(&path);
                if let Some(w) = &self.win {
                    w.request_redraw();
                }
            }
            WindowEvent::MouseInput { state, button: MouseButton::Left, .. } => {
                self.dragging = state == ElementState::Pressed;
            }
            WindowEvent::CursorMoved { position, .. } => {
                if let (Some((px, py)), true) = (self.last_mouse, self.dragging) {
                    let dx = (position.x - px) as f32;
                    let dy = (position.y - py) as f32;
                    self.opts.cam.azim -= dx * 0.4;
                    self.opts.cam.elev = (self.opts.cam.elev + dy * 0.4).clamp(-89.0, 89.0);
                }
                self.last_mouse = Some((position.x, position.y));
                if let Some(w) = &self.win {
                    w.request_redraw();
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let d = match delta {
                    MouseScrollDelta::LineDelta(_, y) => y,
                    MouseScrollDelta::PixelDelta(p) => p.y as f32 * 0.05,
                };
                self.opts.cam.zoom = (self.opts.cam.zoom * (1.0 - d * 0.08)).clamp(0.15, 8.0);
                if let Some(w) = &self.win {
                    w.request_redraw();
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if event.logical_key == Key::Named(NamedKey::Escape) {
                    el.exit();
                }
            }
            _ => {}
        }
    }
}

/// `start`: файл или папка, которые надо открыть сразу. Загрузка идёт уже в окне:
/// сначала грубая версия, потом полное разрешение в фоне.
pub fn run(gpu: Gpu, start: Option<PathBuf>, opts: Opts) -> Result<(), String> {
    // при старте прибираем кэш слоёв: не даём ему расти до десятков гигабайт
    let (freed, dirs) = layers::gc_cache(2_000_000_000, 14);
    if dirs > 0 {
        log_line(&format!("кэш: убрано {dirs} папок, освобождено {:.1} ГБ", freed as f64 / 1e9));
    }
    let el = EventLoop::new().map_err(|e| e.to_string())?;
    let mut app = App {
        gpu,
        opts,
        scene: None,
        win: None,
        surface: None,
        conf: None,
        fb: None,
        blit_bind: None,
        blit: None,
        fmt: wgpu::TextureFormat::Bgra8Unorm,
        last_mouse: None,
        dragging: false,
        pending: None,
        pending_name: String::new(),
        pending_start: start,
        taa_n: 0,
        taa_key: None,
    };
    el.run_app(&mut app).map_err(|e| e.to_string())
}

/// Грубая версия для мгновенного показа: чем больше слоёв, тем сильнее прореживаем.
fn coarse_params(count: usize) -> (usize, usize) {
    let factor = if count > 1500 {
        8
    } else if count > 600 {
        4
    } else if count > 200 {
        2
    } else {
        1
    };
    let step = (count / 600).max(1);
    (step, factor)
}

/// Последовательность Халтона: равномерное субпиксельное дрожание.
fn halton(mut i: u32, base: u32) -> f32 {
    let mut f = 1.0f32;
    let mut r = 0.0f32;
    while i > 0 {
        f /= base as f32;
        r += f * (i % base) as f32;
        i /= base;
    }
    r
}

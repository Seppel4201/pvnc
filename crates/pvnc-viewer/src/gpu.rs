//! GPU presenter for NV12 video frames (Windows, Linux) and for BGRA pictures (VNC, every
//! platform).
//!
//! The two NV12 planes are uploaded as textures; a fragment shader converts BT.709
//! YCbCr to RGB and scales with bilinear filtering into the letterboxed window. BGRA
//! pictures are uploaded as one texture, only the changed area each time.

use std::sync::Arc;

use anyhow::{Context, Result};
use pvnc_media::Nv12Frame;
use winit::window::Window;

const SHADER: &str = r#"
struct Params { scale: vec2<f32>, mode: f32, _pad: f32 };
@group(0) @binding(0) var y_tex: texture_2d<f32>;
@group(0) @binding(1) var uv_tex: texture_2d<f32>;
@group(0) @binding(2) var samp: sampler;
@group(0) @binding(3) var<uniform> params: Params;

struct VsOut { @builtin(position) pos: vec4<f32>, @location(0) uv: vec2<f32> };

@vertex
fn vs(@builtin(vertex_index) i: u32) -> VsOut {
    let x = f32(i & 1u);
    let y = f32((i >> 1u) & 1u);
    var o: VsOut;
    o.pos = vec4<f32>((x * 2.0 - 1.0) * params.scale.x, (1.0 - y * 2.0) * params.scale.y, 0.0, 1.0);
    o.uv = vec2<f32>(x, y);
    return o;
}

@fragment
fn fs(in: VsOut) -> @location(0) vec4<f32> {
    let px = textureSample(y_tex, samp, in.uv);
    if (params.mode > 0.5) {
        // A finished picture (BGRA texture): show as is.
        return vec4<f32>(px.rgb, 1.0);
    }
    // BT.709, limited ("video") range, as produced by hardware encoders.
    let y = (px.r - 16.0 / 255.0) * (255.0 / 219.0);
    let c = (textureSample(uv_tex, samp, in.uv).rg - vec2<f32>(128.0 / 255.0)) * (255.0 / 224.0);
    let r = y + 1.5748 * c.y;
    let g = y - 0.1873 * c.x - 0.4681 * c.y;
    let b = y + 1.8556 * c.x;
    return vec4<f32>(clamp(vec3<f32>(r, g, b), vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
}
"#;

struct Planes {
    y: wgpu::Texture,
    uv: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    size: (u32, u32),
    /// `y` holds a BGRA picture; `uv` is unused.
    bgra: bool,
}

pub struct Renderer {
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    params: wgpu::Buffer,
    planes: Option<Planes>,
}

impl Renderer {
    pub fn new(window: Arc<Window>) -> Result<Self> {
        pollster::block_on(Self::new_async(window))
    }

    async fn new_async(window: Arc<Window>) -> Result<Self> {
        let instance = wgpu::Instance::default();
        let surface = instance
            .create_surface(window.clone())
            .context("create surface")?;
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: Some(&surface),
                force_fallback_adapter: false,
                ..Default::default()
            })
            .await
            .context("no suitable graphics card")?;
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor::default())
            .await?;
        // Log GPU validation errors instead of panicking the presenter thread.
        device.on_uncaptured_error(std::sync::Arc::new(|e| {
            tracing::error!("GPU error: {e}");
        }));

        let caps = surface.get_capabilities(&adapter);
        // The shader outputs gamma-encoded values already: avoid an sRGB surface.
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| f.remove_srgb_suffix() == *f)
            .unwrap_or(caps.formats[0]);
        let present_mode = [wgpu::PresentMode::Mailbox, wgpu::PresentMode::Immediate]
            .into_iter()
            .find(|m| caps.present_modes.contains(m))
            .unwrap_or(wgpu::PresentMode::Fifo);
        let size = window.inner_size();
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode,
            desired_maximum_frame_latency: 1,
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
            color_space: Default::default(),
        };
        surface.configure(&device, &config);

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nv12"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let tex_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nv12"),
            entries: &[
                tex_entry(0),
                tex_entry(1),
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nv12"),
            bind_group_layouts: &[Some(&layout)],
            ..Default::default()
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("nv12"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                targets: &[Some(format.into())],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let params = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("params"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Ok(Self {
            window,
            surface,
            device,
            queue,
            config,
            pipeline,
            layout,
            sampler,
            params,
            planes: None,
        })
    }

    fn ensure_planes(&mut self, w: u32, h: u32, bgra: bool) {
        if self
            .planes
            .as_ref()
            .is_some_and(|p| p.size == (w, h) && p.bgra == bgra)
        {
            return;
        }
        let tex = |label, width, height, format| {
            self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
                texture_binding_view_dimension: None,
            })
        };
        let (y, uv) = if bgra {
            (
                tex("bgra", w, h, wgpu::TextureFormat::Bgra8Unorm),
                tex("unused", 1, 1, wgpu::TextureFormat::Rg8Unorm),
            )
        } else {
            (
                tex("y", w, h, wgpu::TextureFormat::R8Unorm),
                tex(
                    "uv",
                    w.div_ceil(2),
                    h.div_ceil(2),
                    wgpu::TextureFormat::Rg8Unorm,
                ),
            )
        };
        let yv = y.create_view(&Default::default());
        let uvv = uv.create_view(&Default::default());
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("nv12"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&yv),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&uvv),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: self.params.as_entire_binding(),
                },
            ],
        });
        self.planes = Some(Planes {
            y,
            uv,
            bind_group,
            size: (w, h),
            bgra,
        });
    }

    /// Upload the changed area `(x, y, w, h)` of a BGRA picture of `width` x `height`
    /// pixels (`width * 4` bytes per row).
    pub fn upload_bgra(&mut self, width: u32, height: u32, data: &[u8], area: [u32; 4]) {
        let fresh = !self
            .planes
            .as_ref()
            .is_some_and(|p| p.bgra && p.size == (width, height));
        self.ensure_planes(width, height, true);
        let Some(p) = &self.planes else { return };
        // A new texture starts empty: fill all of it.
        let [x, y, w, h] = if fresh { [0, 0, width, height] } else { area };
        if w == 0 || h == 0 {
            return;
        }
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &p.y,
                mip_level: 0,
                origin: wgpu::Origin3d { x, y, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            data,
            wgpu::TexelCopyBufferLayout {
                offset: (y as u64 * width as u64 + x as u64) * 4,
                bytes_per_row: Some(width * 4),
                rows_per_image: None,
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
    }

    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub fn upload(&mut self, f: &Nv12Frame) {
        self.ensure_planes(f.width, f.height, false);
        let Some(p) = &self.planes else { return };
        let write = |tex: &wgpu::Texture, data: &[u8], width, height| {
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: tex,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                data,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(f.pitch),
                    rows_per_image: None,
                },
                wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
            );
        };
        write(&p.y, f.y_plane(), f.width, f.height);
        write(
            &p.uv,
            f.uv_plane(),
            f.width.div_ceil(2),
            f.height.div_ceil(2),
        );
    }

    pub fn render(&mut self) {
        let size = self.window.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }
        if (size.width, size.height) != (self.config.width, self.config.height) {
            self.config.width = size.width;
            self.config.height = size.height;
            self.surface.configure(&self.device, &self.config);
        }
        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(t)
            | wgpu::CurrentSurfaceTexture::Suboptimal(t) => t,
            _ => {
                self.surface.configure(&self.device, &self.config);
                return;
            }
        };
        if let Some(p) = &self.planes {
            // Letterbox: keep the remote aspect ratio.
            let (vw, vh) = (p.size.0 as f32, p.size.1 as f32);
            let (ww, wh) = (size.width as f32, size.height as f32);
            let s = (ww / vw).min(wh / vh);
            let mode = if p.bgra { 1.0 } else { 0.0 };
            let scale = [vw * s / ww, vh * s / wh, mode, 0.0];
            let bytes: Vec<u8> = scale.iter().flat_map(|v| v.to_le_bytes()).collect();
            self.queue.write_buffer(&self.params, 0, &bytes);
        }
        let view = frame.texture.create_view(&Default::default());
        let mut enc = self.device.create_command_encoder(&Default::default());
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("present"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            if let Some(p) = &self.planes {
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, &p.bind_group, &[]);
                pass.draw(0..4, 0..1);
            }
        }
        self.queue.submit([enc.finish()]);
        self.queue.present(frame);
    }
}

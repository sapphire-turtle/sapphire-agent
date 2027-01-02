//! Puts a posed puppet into its view's image.
//!
//! bevy's own 2D materials know neither masks nor these colour rules, so this
//! records its own passes once bevy's cameras are done: each mask set into a
//! layer of a texture, then the meshes back to front.

use std::ops::Range;
use std::sync::Arc;

use bevy::core_pipeline::schedule::camera_driver;
use bevy::prelude::*;
use bevy::render::render_asset::RenderAssets;
use bevy::render::renderer::{RenderContext, RenderDevice, RenderGraph, RenderGraphSystems};
use bevy::render::texture::{GpuImage, TextureCache};
use bevy::render::{Extract, ExtractSchedule, RenderApp};
use bytemuck::{Pod, Zeroable};
use wgpu::util::DeviceExt as _;

/// The view's image as plain bytes, so that colours mix as they are written.
pub const PLAIN: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
const MASK: wgpu::TextureFormat = wgpu::TextureFormat::R8Unorm;
/// Every GPU has this many samples per pixel.
const SAMPLES: u32 = 4;

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct Vertex {
    /// On the picture, -1 to 1 with y up.
    pub at: [f32; 2],
    pub uv: [f32; 2],
    /// Its entry in [`Picture::parts`].
    pub part: u32,
}

/// What the meshes' colours go through; `Part` in the shader.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct Part {
    pub multiply: [f32; 3],
    pub opacity: f32,
    pub screen: [f32; 3],
    pub first_clip: u32,
    pub clip_count: u32,
    pub _pad: [u32; 3],
}

/// How a mesh mixes with what is under it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mix {
    Normal,
    Additive,
    Multiplicative,
}

/// Triangles of one texture.
#[derive(Clone, Debug)]
pub struct Run {
    pub texture: usize,
    pub mix: Mix,
    pub indices: Range<u32>,
}

/// One picture of a puppet.
pub struct Picture {
    /// Where it goes: a target of [`PLAIN`]'s size of pixel.
    pub image: Handle<Image>,
    pub background: Option<[u8; 3]>,
    pub textures: Arc<Vec<Handle<Image>>>,
    pub vertices: Vec<Vertex>,
    pub indices: Vec<u32>,
    pub parts: Vec<Part>,
    /// See the shader.
    pub clips: Vec<u32>,
    /// The meshes of each mask set.
    pub masks: Vec<Vec<Run>>,
    /// Back to front.
    pub runs: Vec<Run>,
}

/// The pictures to draw this tick.
#[derive(Resource, Clone, Default)]
pub struct Pictures(pub Vec<Arc<Picture>>);

pub struct PuppetPass;

impl Plugin for PuppetPass {
    fn build(&self, app: &mut App) {
        app.init_resource::<Pictures>();
        if let Some(render) = app.get_sub_app_mut(RenderApp) {
            render
                .init_resource::<Pictures>()
                .add_systems(ExtractSchedule, extract)
                .add_systems(
                    RenderGraph,
                    draw.after(camera_driver).in_set(RenderGraphSystems::Render),
                );
        }
    }
}

fn extract(pictures: Extract<Res<Pictures>>, mut here: ResMut<Pictures>) {
    here.0.clone_from(&pictures.0);
}

struct Pipelines {
    art: wgpu::BindGroupLayout,
    scene: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    mask: wgpu::RenderPipeline,
    normal: wgpu::RenderPipeline,
    additive: wgpu::RenderPipeline,
    multiplicative: wgpu::RenderPipeline,
}

fn blend(src: wgpu::BlendFactor, dst: wgpu::BlendFactor) -> wgpu::BlendComponent {
    wgpu::BlendComponent {
        src_factor: src,
        dst_factor: dst,
        operation: wgpu::BlendOperation::Add,
    }
}

impl Pipelines {
    fn new(device: &wgpu::Device) -> Self {
        use wgpu::BlendFactor as F;
        let texture = |binding, view_dimension| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension,
                multisampled: false,
            },
            count: None,
        };
        let storage = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only: true },
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        };
        let art = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("puppet art"),
            entries: &[
                texture(0, wgpu::TextureViewDimension::D2),
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let scene = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("puppet scene"),
            entries: &[
                storage(0),
                storage(1),
                texture(2, wgpu::TextureViewDimension::D2Array),
            ],
        });
        let shader = |label, source: &str| {
            device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(label),
                source: wgpu::ShaderSource::Wgsl(source.into()),
            })
        };
        let mask_shader = shader("puppet mask", include_str!("mask.wgsl"));
        let puppet_shader = shader("puppet", include_str!("puppet.wgsl"));
        let pipeline = |shader: &wgpu::ShaderModule, groups, samples, format, mix| {
            let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("puppet"),
                bind_group_layouts: groups,
                immediate_size: 0,
            });
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("puppet"),
                layout: Some(&layout),
                vertex: wgpu::VertexState {
                    module: shader,
                    entry_point: Some("vertex"),
                    compilation_options: Default::default(),
                    buffers: &[Some(wgpu::VertexBufferLayout {
                        array_stride: size_of::<Vertex>() as u64,
                        step_mode: wgpu::VertexStepMode::Vertex,
                        attributes: &wgpu::vertex_attr_array![
                            0 => Float32x2, 1 => Float32x2, 2 => Uint32
                        ],
                    })],
                },
                primitive: Default::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState {
                    count: samples,
                    ..Default::default()
                },
                fragment: Some(wgpu::FragmentState {
                    module: shader,
                    entry_point: Some("fragment"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: Some(mix),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        let over = wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING;
        // In a mask set when in any of its meshes.
        let union = blend(F::One, F::OneMinusSrc);
        let mask = wgpu::BlendState {
            color: union,
            alpha: wgpu::BlendComponent::OVER,
        };
        let groups = [Some(&art), Some(&scene)];
        let puppet = |mix| pipeline(&puppet_shader, &groups, SAMPLES, PLAIN, mix);
        // These two leave what is see-through as it is.
        let keep = blend(F::Zero, F::One);
        let additive = puppet(wgpu::BlendState {
            color: blend(F::One, F::One),
            alpha: keep,
        });
        let multiplicative = puppet(wgpu::BlendState {
            color: blend(F::Dst, F::OneMinusSrcAlpha),
            alpha: keep,
        });
        Self {
            sampler: device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some("puppet"),
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                mipmap_filter: wgpu::MipmapFilterMode::Linear,
                ..Default::default()
            }),
            mask: pipeline(&mask_shader, &groups[..1], 1, MASK, mask),
            normal: puppet(over),
            additive,
            multiplicative,
            art,
            scene,
        }
    }
}

fn colour(rgb: Option<[u8; 3]>) -> wgpu::Color {
    let Some(rgb) = rgb else {
        return wgpu::Color::TRANSPARENT;
    };
    let [r, g, b] = rgb.map(|c| f64::from(c) / 255.0);
    wgpu::Color { r, g, b, a: 1.0 }
}

fn draw(
    pictures: Res<Pictures>,
    images: Res<RenderAssets<GpuImage>>,
    device: Res<RenderDevice>,
    mut cache: ResMut<TextureCache>,
    mut pipelines: Local<Option<Pipelines>>,
    mut ctx: RenderContext,
) {
    if pictures.0.is_empty() {
        return;
    }
    let gpu = pipelines.get_or_insert_with(|| Pipelines::new(device.wgpu_device()));
    for picture in &pictures.0 {
        let textures = picture.textures.iter().map(|t| images.get(t));
        let (Some(target), Some(textures)) = (
            images.get(&picture.image),
            textures.collect::<Option<Vec<_>>>(),
        ) else {
            continue;
        };
        paint(
            gpu, &device, &mut cache, &mut ctx, picture, target, &textures,
        );
    }
}

fn paint(
    gpu: &Pipelines,
    render_device: &RenderDevice,
    cache: &mut TextureCache,
    ctx: &mut RenderContext,
    picture: &Picture,
    target: &GpuImage,
    textures: &[&GpuImage],
) {
    let device = render_device.wgpu_device();
    let size = target.texture_descriptor.size;
    let mut texture = |label, format, layers, sample_count, usage| {
        let descriptor = wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                depth_or_array_layers: layers,
                ..size
            },
            mip_level_count: 1,
            sample_count,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | usage,
            view_formats: &[] as &'static [wgpu::TextureFormat],
        };
        cache.get(render_device, descriptor).texture
    };
    let layers = picture.masks.len().max(1) as u32;
    let masks = texture(
        "puppet masks",
        MASK,
        layers,
        1,
        wgpu::TextureUsages::TEXTURE_BINDING,
    );
    let samples = texture(
        "puppet samples",
        PLAIN,
        1,
        SAMPLES,
        wgpu::TextureUsages::empty(),
    );

    let buffer = |label, contents: &[u8], usage| {
        // A binding cannot be empty.
        let contents = if contents.is_empty() {
            &[0; size_of::<Part>()]
        } else {
            contents
        };
        device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some(label),
            contents,
            usage,
        })
    };
    let vertices = bytemuck::cast_slice(&picture.vertices);
    let vertices = buffer("puppet vertices", vertices, wgpu::BufferUsages::VERTEX);
    let indices = bytemuck::cast_slice(&picture.indices);
    let indices = buffer("puppet indices", indices, wgpu::BufferUsages::INDEX);
    let parts = bytemuck::cast_slice(&picture.parts);
    let parts = buffer("puppet parts", parts, wgpu::BufferUsages::STORAGE);
    let clips = bytemuck::cast_slice(&picture.clips);
    let clips = buffer("puppet clips", clips, wgpu::BufferUsages::STORAGE);

    let art: Vec<wgpu::BindGroup> = textures
        .iter()
        .map(|texture| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("puppet art"),
                layout: &gpu.art,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&texture.texture_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&gpu.sampler),
                    },
                ],
            })
        })
        .collect();
    let all_masks = masks.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::D2Array),
        ..Default::default()
    });
    let scene = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("puppet scene"),
        layout: &gpu.scene,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: parts.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: clips.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::TextureView(&all_masks),
            },
        ],
    });

    let encoder = ctx.command_encoder();
    let mut pass = |view: &wgpu::TextureView, resolve_target, clear, store, runs: &[Run], masks| {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("puppet"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view,
                depth_slice: None,
                resolve_target,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(clear),
                    store,
                },
            })],
            ..Default::default()
        });
        pass.set_vertex_buffer(0, vertices.slice(..));
        pass.set_index_buffer(indices.slice(..), wgpu::IndexFormat::Uint32);
        for run in runs {
            if masks {
                pass.set_pipeline(&gpu.mask);
            } else {
                pass.set_pipeline(match run.mix {
                    Mix::Normal => &gpu.normal,
                    Mix::Additive => &gpu.additive,
                    Mix::Multiplicative => &gpu.multiplicative,
                });
                pass.set_bind_group(1, &scene, &[]);
            }
            pass.set_bind_group(0, &art[run.texture], &[]);
            pass.draw_indexed(run.indices.clone(), 0, 0..1);
        }
    };
    for (layer, runs) in picture.masks.iter().enumerate() {
        let view = masks.create_view(&wgpu::TextureViewDescriptor {
            dimension: Some(wgpu::TextureViewDimension::D2),
            base_array_layer: layer as u32,
            array_layer_count: Some(1),
            ..Default::default()
        });
        let nothing = wgpu::Color::TRANSPARENT;
        pass(&view, None, nothing, wgpu::StoreOp::Store, runs, true);
    }
    let samples = samples.create_view(&Default::default());
    let target = target.texture.create_view(&wgpu::TextureViewDescriptor {
        format: Some(PLAIN),
        ..Default::default()
    });
    pass(
        &samples,
        Some(&*target),
        colour(picture.background),
        wgpu::StoreOp::Discard,
        &picture.runs,
        false,
    );
}

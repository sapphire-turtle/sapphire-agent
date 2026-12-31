//! Small puppets made in the tests.

use ayatsuri_format::model::{ArtMesh, Binding, BindingAxis, Canvas, Model, Parameter, flags};
use ayatsuri_format::payload::{
    Animation, AomPayload, Curve, Expression, ExpressionBlend, ExpressionParam, Interp, Key,
};

/// Half the canvas, which is this many model units wide and high.
pub const SIZE: f32 = 1000.0;

/// A disc of one colour that fills a square picture.
pub fn disc(rgb: [u8; 3]) -> Vec<u8> {
    let side = 128;
    png(image::RgbaImage::from_fn(side, side, |x, y| {
        let from_middle = (x as f32 - 63.5).hypot(y as f32 - 63.5);
        let alpha = ((63.0 - from_middle).clamp(0.0, 1.0) * 255.0) as u8;
        image::Rgba([rgb[0], rgb[1], rgb[2], alpha])
    }))
}

pub fn png(picture: image::RgbaImage) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    picture.write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner()
}

/// The corners of a box around (x, y), y down, half `w` wide and half `h`
/// high.
pub fn quad(x: f32, y: f32, w: f32, h: f32) -> [f32; 8] {
    [x - w, y - h, x + w, y - h, x + w, y + h, x - w, y + h]
}

/// A mesh with a shape at each of `keys` of a parameter, or one shape.
pub fn mesh(id: &str, texture: u32, order: f32, axis: Option<u32>, shapes: &[[f32; 8]]) -> ArtMesh {
    let axes = axis.map(|parameter| BindingAxis {
        parameter,
        keys: vec![0.0, 1.0],
    });
    ArtMesh {
        id: id.into(),
        parent_part: None,
        parent_deformer: None,
        visible: true,
        enabled: true,
        texture,
        flags: flags::DOUBLE_SIDED,
        blend: Default::default(),
        vertex_count: 4,
        uvs: vec![0.0, 0.0, 1.0, 0.0, 1.0, 1.0, 0.0, 1.0],
        indices: vec![0, 1, 2, 0, 2, 3],
        masks: vec![],
        clip_group: None,
        clip_inherit: false,
        binding: Binding {
            curves: vec![],
            axes: axes.into_iter().collect(),
        },
        opacities: vec![1.0; shapes.len()],
        draw_orders: vec![order; shapes.len()],
        positions: shapes.concat(),
        blend_shapes: vec![],
        multiply: vec![],
        screen: vec![],
        skin: None,
    }
}

pub fn parameter(id: &str, min: f32, max: f32, default: f32) -> Parameter {
    Parameter {
        id: id.into(),
        min,
        max,
        default,
        repeat: false,
        decimals: 3,
        blend_shape: false,
    }
}

/// A canvas of [`SIZE`] pixels with the origin in its middle, and nothing on
/// it.
pub fn blank() -> AomPayload {
    let mut model = Model::new();
    model.canvas = Canvas {
        pixels_per_unit: SIZE,
        origin_x: SIZE / 2.0,
        origin_y: SIZE / 2.0,
        width: SIZE,
        height: SIZE,
    };
    AomPayload {
        model,
        ..Default::default()
    }
}

/// A face with two eyes, a mouth and all the parameters we move.
pub fn face() -> AomPayload {
    let mut face = blank();
    face.model.parameters = vec![
        parameter("ParamEyeLOpen", 0.0, 1.0, 1.0),
        parameter("ParamEyeROpen", 0.0, 1.0, 1.0),
        parameter("ParamMouthOpenY", 0.0, 1.0, 0.0),
        parameter("ParamEyeBallX", -1.0, 1.0, 0.0),
        parameter("ParamEyeBallY", -1.0, 1.0, 0.0),
        parameter("ParamAngleX", -30.0, 30.0, 0.0),
        parameter("ParamAngleY", -30.0, 30.0, 0.0),
        parameter("ParamArm", 0.0, 10.0, 0.0),
    ];
    let eye = |x| [quad(x, -0.1, 0.07, 0.004), quad(x, -0.1, 0.07, 0.09)];
    face.model.art_meshes = vec![
        mesh("Face", 0, 400.0, None, &[quad(0.0, 0.0, 0.4, 0.42)]),
        mesh("EyeL", 1, 500.0, Some(0), &eye(0.15)),
        mesh("EyeR", 1, 500.0, Some(1), &eye(-0.15)),
        mesh(
            "Mouth",
            2,
            500.0,
            Some(2),
            &[quad(0.0, 0.2, 0.08, 0.004), quad(0.0, 0.2, 0.07, 0.06)],
        ),
    ];
    face.textures = [[255, 224, 205], [60, 40, 90], [200, 70, 80]]
        .map(|rgb| disc(rgb).into())
        .to_vec();
    face
}

/// An animation of `seconds` that moves a parameter in a straight line.
pub fn animation(name: &str, seconds: f32, param: &str, from: f32, to: f32) -> Animation {
    let key = |time, value| Key {
        time,
        value,
        interp: Interp::Linear,
    };
    Animation {
        name: name.into(),
        fps: 30.0,
        duration: seconds,
        curves: vec![Curve {
            id: param.into(),
            keys: vec![key(0.0, from), key(seconds, to)],
            ..Default::default()
        }],
        ..Default::default()
    }
}

pub fn expression(name: &str, params: &[(&str, f32, ExpressionBlend)]) -> Expression {
    let params = params.iter().map(|(id, value, blend)| ExpressionParam {
        id: id.to_string(),
        value: *value,
        blend: *blend,
    });
    Expression {
        name: name.into(),
        params: params.collect(),
        ..Default::default()
    }
}

pub fn aom(payload: &AomPayload) -> Vec<u8> {
    ayatsuri_format::writer::write(payload).unwrap()
}

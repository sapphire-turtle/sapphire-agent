//! Draws generated `.aom` files and checks the pixels.

mod common;
#[allow(dead_code)]
#[path = "../src/puppet/fixture.rs"]
mod fixture;

use std::time::{Duration, Instant};

use ayatsuri_format::model::{ArtMesh, flags};
use ayatsuri_format::payload::AomPayload;
use common::{Picture, Worker, face_view};
use fixture::{animation, aom, blank, disc, face, mesh, png, quad};
use sapphire_agent_core::render::*;

const SIDE: u32 = 400;
const NOTHING: [u8; 4] = [0; 4];

fn solid(rgb: [u8; 3]) -> Vec<u8> {
    let [r, g, b] = rgb;
    png(image::RgbaImage::from_pixel(
        8,
        8,
        image::Rgba([r, g, b, 255]),
    ))
}

/// Meshes on a blank canvas, each with a texture of one colour.
fn puppet(meshes: Vec<ArtMesh>, colours: &[[u8; 3]]) -> AomPayload {
    let mut puppet = blank();
    puppet.model.art_meshes = meshes;
    puppet.textures = colours.iter().map(|c| solid(*c).into()).collect();
    puppet
}

fn whole() -> [f32; 8] {
    quad(0.0, 0.0, 0.5, 0.5)
}

struct Stage {
    worker: Worker,
    _dir: tempfile::TempDir,
}

fn show(puppet: &AomPayload, config: &str, spec: ViewSpec) -> Stage {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("パペット.aom"), aom(puppet)).unwrap();
    std::fs::write(
        dir.path().join("avatar.toml"),
        format!("[puppet]\nmodel = \"パペット.aom\"\n{config}"),
    )
    .unwrap();
    let mut worker = Worker::start(dir.path());
    worker.ready();
    worker.send(&ToWorker::Open { view: 1, spec });
    worker.wait(|m, _| match m {
        FromWorker::Loaded {
            renderer: Renderer::Puppet,
            ..
        } => Some(()),
        FromWorker::ViewError { reason, .. } => panic!("{reason}"),
        _ => None,
    });
    Stage { worker, _dir: dir }
}

/// The whole canvas over nothing, 400 pixels for its 1000.
fn full() -> ViewSpec {
    ViewSpec {
        width: SIDE,
        height: SIDE,
        framing: Framing::Full,
        background: None,
        format: FrameFormat::RgbaLz4,
        max_fps: 30,
        ..face_view()
    }
}

fn picture(puppet: &AomPayload) -> Picture {
    let stage = show(puppet, "", full());
    stage.worker.still((SIDE, SIDE)).remove(&1).unwrap()
}

#[track_caller]
fn assert_near(got: [u8; 4], want: [u8; 4]) {
    let near = got.iter().zip(want).all(|(a, b)| a.abs_diff(b) <= 2);
    assert!(near, "{got:?}, not {want:?}");
}

#[test]
#[ignore = "needs a GPU"]
fn eyes_open_then_close() {
    let stage = show(&face(), "", full());
    let open = stage.worker.still((SIDE, SIDE)).remove(&1).unwrap();
    open.save("puppet");
    // An eye, above its middle; y points down.
    let eye = (260, 140);
    assert_near(open.at(eye.0, eye.1), [60, 40, 90, 255]);
    let end = Instant::now() + Duration::from_secs(8);
    loop {
        assert!(Instant::now() < end, "no blink");
        let wait = Duration::from_secs(1);
        if let Some(closed) = stage.worker.picture_within(1, (SIDE, SIDE), wait)
            && closed.at(eye.0, eye.1) == [255, 224, 205, 255]
        {
            assert_eq!(closed.at(140, 140), [255, 224, 205, 255]);
            break;
        }
    }
}

#[test]
#[ignore = "needs a GPU"]
fn an_action_moves_it() {
    let mut face = face();
    face.animations = vec![animation("talk", 1.0, "ParamMouthOpenY", 1.0, 1.0)];
    let mut stage = show(&face, "[puppet.actions]\nsay = \"talk\"\n", full());
    let mouth = (200, 295);
    let shut = stage.worker.still((SIDE, SIDE)).remove(&1).unwrap();
    assert_near(shut.at(mouth.0, mouth.1), [255, 224, 205, 255]);
    stage.worker.send(&ToWorker::Action {
        view: 1,
        name: "say".into(),
    });
    std::thread::sleep(Duration::from_millis(500));
    let mut red = false;
    let end = Instant::now() + Duration::from_secs(1);
    while Instant::now() < end {
        let wait = Duration::from_millis(100);
        if let Some(open) = stage.worker.picture_within(1, (SIDE, SIDE), wait) {
            red |= open.at(mouth.0, mouth.1) == [200, 70, 80, 255];
        }
    }
    assert!(red);
}

#[test]
#[ignore = "needs a GPU"]
fn draw_order_decides_what_covers() {
    for (order, top) in [(400.0, [0, 200, 0, 255]), (600.0, [200, 0, 0, 255])] {
        let meshes = vec![
            mesh("Red", 0, order, None, &[whole()]),
            mesh("Green", 1, 500.0, None, &[whole()]),
        ];
        let picture = picture(&puppet(meshes, &[[200, 0, 0], [0, 200, 0]]));
        assert_near(picture.at(200, 200), top);
    }
}

#[test]
#[ignore = "needs a GPU"]
fn opacity_and_multiply_and_screen_tint() {
    let mut tinted = mesh("M", 0, 500.0, None, &[whole()]);
    tinted.multiply = vec![0.5, 1.0, 1.0];
    tinted.screen = vec![0.0, 0.0, 0.5];
    let colours = [[200, 100, 50]];
    let picture_1 = picture(&puppet(vec![tinted.clone()], &colours));
    assert_near(picture_1.at(200, 200), [100, 100, 153, 255]);
    tinted.opacities = vec![0.5];
    let picture_2 = picture(&puppet(vec![tinted], &colours));
    assert_near(picture_2.at(200, 200), [50, 50, 76, 128]);
}

#[test]
#[ignore = "needs a GPU"]
fn additive_and_multiplicative_blend() {
    for (flag, rgb, want) in [
        (flags::BLEND_ADDITIVE, [50, 100, 200], [150, 200, 255, 255]),
        (
            flags::BLEND_MULTIPLICATIVE,
            [128, 255, 0],
            [50, 100, 0, 255],
        ),
    ] {
        let mut over = mesh("Over", 1, 600.0, None, &[whole()]);
        over.flags |= flag;
        let meshes = vec![mesh("Under", 0, 500.0, None, &[whole()]), over];
        let picture = picture(&puppet(meshes, &[[100, 100, 100], rgb]));
        assert_near(picture.at(200, 200), want);
    }
}

const RED: [u8; 4] = [200, 0, 0, 255];

/// Red all over, in a mask on the left half.
fn masked() -> AomPayload {
    let mut red = mesh("Red", 1, 600.0, None, &[whole()]);
    red.masks = vec![0];
    let mask = mesh("Mask", 0, 500.0, None, &[quad(-0.25, 0.0, 0.25, 0.5)]);
    puppet(vec![mask, red], &[[0, 0, 200], [200, 0, 0]])
}

#[test]
#[ignore = "needs a GPU"]
fn a_mask_clips() {
    let picture = picture(&masked());
    assert_near(picture.at(100, 200), RED);
    assert_near(picture.at(300, 200), NOTHING);
}

#[test]
#[ignore = "needs a GPU"]
fn an_inverted_mask_cuts_out() {
    let mut puppet = masked();
    puppet.model.art_meshes[1].flags |= flags::INVERTED_MASK;
    let picture = picture(&puppet);
    assert_near(picture.at(100, 200), [0, 0, 200, 255]);
    assert_near(picture.at(300, 200), RED);
}

#[test]
#[ignore = "needs a GPU"]
fn an_inherited_mask_clips_twice() {
    let mut top = mesh("Top", 0, 500.0, None, &[quad(0.0, -0.25, 0.5, 0.25)]);
    top.masks = vec![0];
    let mut puppet = masked();
    let red = &mut puppet.model.art_meshes[1];
    red.masks = vec![2];
    red.clip_inherit = true;
    puppet.model.art_meshes.push(top);
    // A hidden mask clips all the same.
    puppet.model.art_meshes[0].visible = false;
    puppet.model.art_meshes[2].visible = false;
    let picture = picture(&puppet);
    assert_near(picture.at(100, 100), RED);
    for (x, y) in [(300, 100), (100, 300), (300, 300)] {
        assert_near(picture.at(x, y), NOTHING);
    }
}

#[test]
#[ignore = "needs a GPU"]
fn edges_carry_no_dark_fringe() {
    let mut puppet = blank();
    puppet.model.art_meshes = vec![mesh("Disc", 0, 500.0, None, &[quad(0.0, 0.0, 0.1, 0.1)])];
    puppet.textures = vec![disc([255; 3]).into()];
    let picture = picture(&puppet);
    let mut edges = 0;
    for [r, g, b, a] in picture.px.iter().copied() {
        // Less than this and a byte cannot tell.
        if a >= 64 {
            edges += u32::from(a < 255);
            for c in [r, g, b] {
                let colour = u32::from(c) * 255 / u32::from(a);
                assert!(colour > 250, "{:?}", [r, g, b, a]);
            }
        }
    }
    assert!(edges > 20, "{edges}");
}

#[test]
#[ignore = "needs a GPU"]
fn face_uses_the_configured_crop() {
    // 100 pixels of the canvas, from (600, 100).
    let spot = mesh("Spot", 0, 500.0, None, &[quad(0.15, -0.35, 0.05, 0.05)]);
    let spec = ViewSpec {
        format: FrameFormat::RgbaLz4,
        ..face_view()
    };
    let config = "face = [500, 0, 500, 375]\n";
    let stage = show(&puppet(vec![spot], &[[0, 200, 0]]), config, spec);
    let picture = stage.worker.still((320, 240)).remove(&1).unwrap();
    let blank = Picture::filled(320, 240, [200, 30, 40, 255]);
    assert_eq!(picture.differing(&blank).rect, [64, 64, 64, 64]);
    assert_near(picture.at(96, 96), [0, 200, 0, 255]);
    assert_near(picture.at(10, 10), [200, 30, 40, 255]);
}

/// The last refusal of view 1 up to now.
fn refusal(stage: &mut Stage) -> Option<String> {
    let refusal = std::cell::RefCell::new(None);
    // An answer goes ahead of what its tick finds out, so ask twice.
    for ping in [8, 9] {
        stage.worker.send(&ToWorker::Ping { n: ping });
        stage.worker.wait(|m, _| match m {
            FromWorker::ViewError { reason, .. } => {
                *refusal.borrow_mut() = Some(reason.clone());
                None
            }
            FromWorker::Pong { n } if *n == ping => Some(()),
            _ => None,
        });
    }
    refusal.into_inner()
}

#[test]
#[ignore = "needs a GPU"]
fn a_view_is_resized_while_the_config_is_broken() {
    let mut stage = show(&face(), "", full());
    std::fs::write(stage._dir.path().join("avatar.toml"), "[puppet").unwrap();
    stage.worker.send(&ToWorker::Reload);
    assert!(refusal(&mut stage).is_some());
    let spec = ViewSpec {
        width: 200,
        height: 200,
        ..full()
    };
    stage.worker.send(&ToWorker::Update { view: 1, spec });
    assert_eq!(refusal(&mut stage), None);
    // Smaller frames of the old size would pass for the new one.
    let small = stage.worker.picture(1, (200, 200));
    assert_near(small.at(130, 70), [60, 40, 90, 255]);
}

#[test]
#[ignore = "needs a GPU"]
fn a_mode_the_avatar_lacks_is_refused_once_and_the_view_goes_on() {
    let mut stage = show(&face(), "", full());
    let spec = ViewSpec {
        width: 200,
        height: 200,
        mode: DisplayMode::Vrm,
        ..full()
    };
    stage.worker.send(&ToWorker::Update {
        view: 1,
        spec: spec.clone(),
    });
    assert!(refusal(&mut stage).is_some());
    let small = stage.worker.picture(1, (200, 200));
    assert_near(small.at(130, 70), [60, 40, 90, 255]);
    let spec = ViewSpec {
        width: 100,
        height: 100,
        ..spec
    };
    stage.worker.send(&ToWorker::Update { view: 1, spec });
    assert_eq!(refusal(&mut stage), None);
    let smaller = stage.worker.picture(1, (100, 100));
    assert_near(smaller.at(65, 35), [60, 40, 90, 255]);
}

//! Draws an avatar of two generated pictures.

mod common;

use std::path::Path;
use std::process::Command;

use common::{Worker, face_view};
use image::{Rgba, RgbaImage};
use sapphire_agent_core::render::*;

/// A green picture of 400x800, and one that is red where the mouth would be.
fn avatar() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    RgbaImage::from_pixel(400, 800, Rgba([0, 200, 0, 255]))
        .save(dir.path().join("base.png"))
        .unwrap();
    RgbaImage::from_fn(400, 800, |x, y| {
        let mouth = (180..220).contains(&x) && (80..120).contains(&y);
        Rgba(if mouth { [200, 0, 0, 255] } else { [0; 4] })
    })
    .save(dir.path().join("happy.png"))
    .unwrap();
    RgbaImage::new(10, 10)
        .save(dir.path().join("small.png"))
        .unwrap();
    let config = "[sprite]\ndefault_pose = \"normal\"\nface = [120, 40, 160, 120]\n\
                  [sprite.poses.normal]\nbase = \"base.png\"\n\
                  [sprite.poses.normal.expressions]\nhappy = \"happy.png\"\nsad = \"small.png\"\n";
    std::fs::write(dir.path().join("avatar.toml"), config).unwrap();
    dir
}

fn near(got: [u8; 4], want: [u8; 4]) -> bool {
    got.iter().zip(want).all(|(a, b)| a.abs_diff(b) < 4)
}

#[test]
#[ignore = "needs a GPU"]
fn a_sprite_shows_its_overlay() {
    let dir = avatar();
    let mut worker = Worker::start(dir.path());
    worker.ready();
    let spec = ViewSpec {
        format: FrameFormat::RgbaLz4,
        ..face_view()
    };
    worker.send(&ToWorker::Open {
        view: 1,
        spec: spec.clone(),
    });
    let full = ViewSpec {
        framing: Framing::Full,
        background: None,
        ..spec
    };
    worker.send(&ToWorker::Open {
        view: 2,
        spec: full,
    });
    for _ in 0..2 {
        let caps = worker.wait(|m, _| match m {
            FromWorker::Loaded {
                renderer: Renderer::Sprite,
                caps,
                ..
            } => Some(caps.clone()),
            FromWorker::ViewError { reason, .. } => panic!("{reason}"),
            _ => None,
        });
        // `small.png` does not fit the others.
        assert_eq!(caps.expressions, ["neutral", "happy"]);
    }
    let shown = worker.still((320, 240));
    let (face, full) = (&shown[&1], &shown[&2]);
    assert!(
        near(face.at(160, 120), [0, 200, 0, 255]),
        "{:?}",
        face.at(160, 120)
    );
    assert!(near(face.at(2, 2), [0, 200, 0, 255]));
    // The whole picture is 120 wide and 240 high in the middle.
    let green = full.differing(&common::Picture::filled(320, 240, [0; 4]));
    assert_eq!(green.rect, [100, 0, 120, 240]);

    // A weak smile is still a whole picture, not half of one.
    worker.send(&ToWorker::Expression {
        view: 1,
        name: "happy".into(),
        intensity: 0.5,
    });
    std::thread::sleep(std::time::Duration::from_millis(400));
    let smile = worker.still((320, 240)).remove(&1).unwrap();
    // The face shows 120..280 by 40..160 at twice the size.
    for (x, y, red) in [
        (160, 120, true),
        (124, 84, true),
        (196, 156, true),
        (116, 120, false),
        (160, 164, false),
    ] {
        let want = if red {
            [200, 0, 0, 255]
        } else {
            [0, 200, 0, 255]
        };
        assert!(
            near(smile.at(x, y), want),
            "({x}, {y}): {:?}",
            smile.at(x, y)
        );
    }
}

fn snapshot(avatar: &Path, out: &Path) -> std::process::Output {
    Command::new(common::exe())
        .arg(avatar)
        .arg("--snapshot")
        .arg(out)
        .output()
        .unwrap()
}

#[test]
#[ignore = "needs a GPU"]
fn a_snapshot_writes_every_expression() {
    let dir = avatar();
    let out = dir.path().join("out");
    let run = snapshot(dir.path(), &out);
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let printed = String::from_utf8(run.stdout).unwrap();
    assert!(printed.contains("face-happy.png"), "{printed}");
    let open = |name: &str| image::open(out.join(name)).unwrap().to_rgba8();
    let middle = |name: &str| {
        let picture = open(name);
        picture
            .get_pixel(picture.width() / 2, picture.height() / 2)
            .0
    };
    assert!(near(middle("face-neutral.png"), [0, 200, 0, 255]));
    assert!(near(middle("face-happy.png"), [200, 0, 0, 255]));
    let full = open("full-neutral.png");
    assert_eq!(full.get_pixel(0, 450).0, [0; 4]);
    assert!(near(full.get_pixel(300, 450).0, [0, 200, 0, 255]));

    let empty = tempfile::tempdir().unwrap();
    let run = snapshot(empty.path(), &out);
    assert!(!run.status.success());
    assert!(String::from_utf8_lossy(&run.stderr).contains("no avatar"));
}

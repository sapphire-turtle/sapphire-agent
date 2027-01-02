//! Draws the model named by `SAPPHIRE_TEST_VRM` (VRM 1.0; the consortium's
//! Seed-san does).

mod common;
#[allow(dead_code)]
#[path = "../src/glb.rs"]
mod glb;

use std::time::{Duration, Instant};

use common::{Picture, Worker, face_view};
use sapphire_agent_core::render::*;

/// An avatar folder with the test model under a Japanese name.
fn avatar() -> tempfile::TempDir {
    let model = std::env::var("SAPPHIRE_TEST_VRM").expect("SAPPHIRE_TEST_VRM names a model");
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("vrm")).unwrap();
    std::fs::copy(model, dir.path().join("vrm/サフィーナ.vrm")).unwrap();
    std::fs::write(
        dir.path().join("avatar.toml"),
        "[vrm]\nmodel = \"vrm/サフィーナ.vrm\"\n",
    )
    .unwrap();
    dir
}

/// Lossless, over a background.
fn face() -> ViewSpec {
    ViewSpec {
        format: FrameFormat::RgbaLz4,
        max_fps: 30,
        ..face_view()
    }
}

fn open(worker: &mut Worker, view: u32, spec: ViewSpec) {
    worker.ready();
    worker.send(&ToWorker::Open { view, spec });
}

fn loaded(worker: &Worker, view: u32) -> sapphire_agent_core::AvatarCaps {
    worker.wait(|m, _| match m {
        FromWorker::Loaded {
            view: v,
            renderer: Renderer::Vrm,
            caps,
        } if *v == view => Some(caps.clone()),
        FromWorker::ViewError { reason, .. } => panic!("{reason}"),
        _ => None,
    })
}

#[test]
#[ignore = "needs a GPU"]
fn a_japanese_file_name_loads() {
    let dir = avatar();
    let mut worker = Worker::start(dir.path());
    open(&mut worker, 1, face());
    let caps = loaded(&worker, 1);
    assert!(caps.expressions.contains(&"happy".to_owned()), "{caps:?}");
    let picture = worker.picture(1, (320, 240));
    // Someone stands before the background.
    let drawn = picture.differing(&Picture::filled(320, 240, [200, 30, 40, 255]));
    assert!(drawn.count > 320 * 240 / 5, "{drawn:?}");
}

#[test]
#[ignore = "needs a GPU"]
fn blink_changes_the_eyes_only() {
    let dir = avatar();
    let mut worker = Worker::start(dir.path());
    open(&mut worker, 1, face());
    loaded(&worker, 1);
    // Hair settles first.
    let open_eyes = worker.still((320, 240)).remove(&1).unwrap();
    let end = Instant::now() + Duration::from_secs(8);
    let mut widest = None;
    while Instant::now() < end {
        let Some(picture) = worker.picture_within(1, (320, 240), Duration::from_secs(1)) else {
            continue;
        };
        let change = open_eyes.differing(&picture);
        if change.visible
            && widest
                .as_ref()
                .is_none_or(|(w, _): &(common::Change, Picture)| w.count < change.count)
        {
            picture.save("blink");
            widest = Some((change, picture));
        }
    }
    let (change, blink) = widest.expect("a blink within 8 s");
    assert!(change.count < 320 * 240 / 20, "{change:?}");
    // Outside the eyes, only hair moves.
    let eyes = [122, 82, 76, 32];
    let rest = open_eyes.without(eyes).differing(&blink.without(eyes));
    assert!(rest.count < change.count / 4, "{change:?}, {rest:?}");
}

#[test]
#[ignore = "needs a GPU"]
fn arms_hang_without_an_idle() {
    let dir = avatar();
    let mut worker = Worker::start(dir.path());
    open(
        &mut worker,
        1,
        ViewSpec {
            width: 900,
            height: 900,
            framing: Framing::Full,
            background: None,
            ..face()
        },
    );
    loaded(&worker, 1);
    let picture = worker.still((900, 900)).remove(&1).unwrap();
    picture.save("full");
    let rect = picture.differing(&Picture::filled(900, 900, [0; 4])).rect;
    let [x, y, _, height] = rect;
    // The whole body, with a margin.
    assert!(y > 5 && y + height < 895 && height > 750, "{rect:?}");
    // From the middle to the hand on the left, a T-pose is half as wide as it
    // is tall. (On the right Seed-san has a third arm.)
    assert!((450 - x) * 10 < height * 3, "{rect:?}");
}

/// Each view shows its own character, not the other's too.
#[test]
#[ignore = "needs a GPU"]
fn views_do_not_see_each_other() {
    let dir = avatar();
    let mut worker = Worker::start(dir.path());
    open(&mut worker, 1, face());
    loaded(&worker, 1);
    worker.send(&ToWorker::Open {
        view: 2,
        spec: face(),
    });
    loaded(&worker, 2);
    let before = worker.still((320, 240));
    worker.send(&ToWorker::Expression {
        view: 2,
        name: "happy".into(),
        intensity: 1.0,
    });
    std::thread::sleep(Duration::from_millis(300));
    let mut after = before.clone();
    after.extend(worker.still((320, 240)));
    before[&1].save("neutral");
    after[&2].save("happy");
    let same = before[&1].differing(&after[&1]);
    assert!(!same.visible, "the first view changed: {same:?}");
    assert!(!before[&1].differing(&before[&2]).visible);
    let smile = before[&2].differing(&after[&2]);
    assert!(smile.visible, "no smile: {smile:?}");
}

/// The worker ticks faster than this view is drawn, as a release build does
/// at any rate: its model is out of sight between two pictures.
#[test]
#[ignore = "needs a GPU"]
fn a_face_moves_in_a_view_drawn_now_and_then() {
    let dir = avatar();
    let mut worker = Worker::start(dir.path());
    let spec = ViewSpec {
        max_fps: 5,
        ..face()
    };
    open(&mut worker, 1, spec);
    loaded(&worker, 1);
    let before = worker.still((320, 240)).remove(&1).unwrap();
    worker.send(&ToWorker::Expression {
        view: 1,
        name: "happy".into(),
        intensity: 1.0,
    });
    std::thread::sleep(Duration::from_millis(600));
    let after = worker.still((320, 240)).remove(&1).unwrap();
    let smile = before.differing(&after);
    assert!(smile.visible, "no smile: {smile:?}");
}

#[test]
#[ignore = "needs a GPU"]
fn a_broken_model_does_not_stop_the_others() {
    let dir = avatar();
    let mut worker = Worker::start(dir.path());
    open(&mut worker, 1, face());
    loaded(&worker, 1);
    std::fs::write(dir.path().join("vrm/サフィーナ.vrm"), b"glTF cut").unwrap();
    worker.send(&ToWorker::Reload);
    let reason = worker.wait(|m, _| match m {
        FromWorker::ViewError { view: 1, reason } => Some(reason.clone()),
        _ => None,
    });
    assert!(reason.contains("サフィーナ.vrm"), "{reason}");
    // The old character is still there, and still moves.
    worker.send(&ToWorker::Expression {
        view: 1,
        name: "happy".into(),
        intensity: 1.0,
    });
    let picture = worker.picture(1, (320, 240));
    let drawn = picture.differing(&Picture::filled(320, 240, [200, 30, 40, 255]));
    assert!(drawn.count > 320 * 240 / 5, "{drawn:?}");
}

/// How far the character's hand on the left is from the middle, in percent of
/// its height.
fn reach(picture: &Picture, side: u32) -> u32 {
    let blank = Picture::filled(side, side, [0; 4]);
    let [x, _, _, height] = picture.differing(&blank).rect;
    (side / 2 - x) * 100 / height
}

#[test]
#[ignore = "needs a GPU"]
fn an_action_plays_once_and_a_reload_reads_the_files_again() {
    let dir = avatar();
    let config = dir.path().join("avatar.toml");
    let model = std::fs::read_to_string(&config).unwrap();
    std::fs::write(dir.path().join("idle.vrma"), glb::arms(1.2)).unwrap();
    std::fs::write(dir.path().join("spread.vrma"), glb::arms(0.0)).unwrap();
    std::fs::write(dir.path().join("bad.vrma"), b"glTF cut").unwrap();
    let actions = "[vrm.actions]\nspread = \"spread.vrma\"\nbad = \"bad.vrma\"\n";
    std::fs::write(&config, format!("{model}idle = \"idle.vrma\"\n{actions}")).unwrap();
    let mut worker = Worker::start(dir.path());
    let spec = ViewSpec {
        width: 400,
        height: 400,
        framing: Framing::Full,
        background: None,
        ..face()
    };
    open(&mut worker, 1, spec);
    // One broken clip does not keep the character away.
    assert_eq!(loaded(&worker, 1).actions, ["spread"]);
    let idle = reach(&worker.still((400, 400))[&1], 400);
    assert!(idle < 35, "{idle}");

    worker.send(&ToWorker::Action {
        view: 1,
        name: "spread".into(),
    });
    let mut widest = 0;
    let end = Instant::now() + Duration::from_secs(3);
    while Instant::now() < end {
        if let Some(picture) = worker.picture_within(1, (400, 400), Duration::from_millis(200)) {
            widest = widest.max(reach(&picture, 400));
        }
    }
    assert!(widest > 40, "{widest}");
    let after = reach(&worker.still((400, 400))[&1], 400);
    assert!(after.abs_diff(idle) <= 1, "{idle}, then {after}");

    // The same file name, with other contents.
    std::fs::write(dir.path().join("idle.vrma"), glb::arms(0.0)).unwrap();
    worker.send(&ToWorker::Reload);
    loaded(&worker, 1);
    let spread = reach(&worker.still((400, 400))[&1], 400);
    assert!(spread > 40, "{spread}");
}

/// The model with its JSON changed.
fn edited(model: &[u8], edit: impl FnOnce(&mut serde_json::Value)) -> Vec<u8> {
    let word = |at: usize| u32::from_le_bytes(model[at..at + 4].try_into().unwrap()) as usize;
    let end = 20 + word(12);
    let mut json: serde_json::Value = serde_json::from_slice(&model[20..end]).unwrap();
    edit(&mut json);
    let mut json = serde_json::to_vec(&json).unwrap();
    json.resize(json.len().next_multiple_of(4), b' ');
    let length = 20 + json.len() + model.len() - end;
    let mut out = model[..8].to_vec();
    out.extend((length as u32).to_le_bytes());
    out.extend((json.len() as u32).to_le_bytes());
    out.extend(b"JSON");
    out.extend(json);
    out.extend(&model[end..]);
    out
}

#[test]
#[ignore = "needs a GPU"]
fn a_model_without_its_texture_is_refused() {
    let dir = avatar();
    let file = dir.path().join("vrm/サフィーナ.vrm");
    let model = std::fs::read(&file).unwrap();
    let model = edited(&model, |json| {
        json["images"][0] = serde_json::json!({ "uri": "missing.png" });
    });
    std::fs::write(&file, model).unwrap();
    let mut worker = Worker::start(dir.path());
    open(&mut worker, 1, face());
    let reason = worker.wait(|m, _| match m {
        FromWorker::Loaded { .. } => panic!("it loaded"),
        FromWorker::ViewError { view: 1, reason } => Some(reason.clone()),
        _ => None,
    });
    assert!(reason.contains("missing.png"), "{reason}");
}

/// A chibi's head is far bigger for its height than an adult's.
#[test]
#[ignore = "needs a GPU"]
fn a_face_view_shows_all_of_a_big_head() {
    let dir = avatar();
    let file = dir.path().join("vrm/サフィーナ.vrm");
    let model = edited(&std::fs::read(&file).unwrap(), |json| {
        let bones = &json["extensions"]["VRMC_vrm"]["humanoid"]["humanBones"];
        let head = bones["head"]["node"].as_u64().unwrap() as usize;
        json["nodes"][head]["scale"] = serde_json::json!([1.8, 1.8, 1.8]);
    });
    std::fs::write(&file, model).unwrap();
    let mut worker = Worker::start(dir.path());
    open(&mut worker, 1, face());
    loaded(&worker, 1);
    let picture = worker.still((320, 240)).remove(&1).unwrap();
    picture.save("big-head");
    let blank = Picture::filled(320, 240, [200, 30, 40, 255]);
    let [_, top, _, _] = picture.differing(&blank).rect;
    assert!((2..30).contains(&top), "the head begins at row {top}");
}

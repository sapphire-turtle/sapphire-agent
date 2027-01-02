//! The worker as a process, from outside.

mod common;

use common::{Worker, face_view};
use sapphire_agent_core::render::*;

#[test]
#[ignore = "needs a GPU"]
fn the_worker_answers_ready_and_sends_a_frame() {
    let dir = tempfile::tempdir().unwrap();
    let mut worker = Worker::start(dir.path());
    worker.ready();
    worker.send(&ToWorker::Open {
        view: 4,
        spec: face_view(),
    });
    let reason = worker.wait(|m, _| match m {
        FromWorker::ViewError { view: 4, reason } => Some(reason.clone()),
        _ => None,
    });
    assert!(reason.contains("no avatar"), "{reason}");
    let picture = worker.wait(|m, payload| match m {
        FromWorker::Frame {
            view: 4,
            tag: None,
            size: [320, 240],
            rect: [0, 0, 320, 240],
            format: FrameFormat::Jpeg,
        } => Some(image::load_from_memory(payload).unwrap().to_rgb8()),
        _ => None,
    });
    assert_eq!(picture.dimensions(), (320, 240));
    // The background, give or take the JPEG.
    for (got, want) in picture.get_pixel(160, 120).0.iter().zip([200u8, 30, 40]) {
        assert!(got.abs_diff(want) < 6, "{:?}", picture.get_pixel(160, 120));
    }

    // The mouth's place in the reply comes back on a frame, even one that
    // looks like the last.
    let tag = AudioTag {
        reply: 3,
        sample: 960,
    };
    worker.send(&ToWorker::Mouth {
        view: 4,
        open: 0.5,
        tag,
    });
    worker.wait(|m, _| match m {
        FromWorker::Frame { tag: Some(t), .. } => {
            assert_eq!(*t, tag);
            Some(())
        }
        _ => None,
    });
    worker.send(&ToWorker::MouthEnd { view: 4 });

    // Resized and see-through: each frame says which size it was drawn for.
    worker.send(&ToWorker::Update {
        view: 4,
        spec: ViewSpec {
            width: 301,
            height: 77,
            background: None,
            format: FrameFormat::RgbaLz4,
            ..face_view()
        },
    });
    worker.wait(|m, payload| match m {
        FromWorker::Frame {
            format: FrameFormat::RgbaLz4,
            size,
            rect,
            ..
        } => {
            assert_eq!(*size, [301, 77]);
            assert_eq!((*rect, payload.len()), ([0; 4], 0));
            Some(())
        }
        FromWorker::Frame { size, .. } => {
            assert_eq!(*size, [320, 240]);
            None
        }
        _ => None,
    });

    // A still picture is sent once: the answer to a later ping comes with no
    // frame before it.
    std::thread::sleep(std::time::Duration::from_millis(500));
    worker.send(&ToWorker::Ping { n: 7 });
    worker.wait(|m, _| match m {
        FromWorker::Pong { n: 7 } => Some(()),
        FromWorker::Frame { .. } => panic!("a repeated frame"),
        _ => None,
    });
    assert!(worker.finish().success());
}

#[test]
#[ignore = "needs a GPU"]
fn a_view_of_no_size_is_refused_and_the_worker_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    let mut worker = Worker::start(dir.path());
    worker.ready();
    for (view, width) in [(1, 0), (2, 100_000)] {
        worker.send(&ToWorker::Open {
            view,
            spec: ViewSpec {
                width,
                ..face_view()
            },
        });
        worker.wait(|m, _| match m {
            FromWorker::ViewError { view: v, .. } if *v == view => Some(()),
            _ => None,
        });
    }
    worker.send(&ToWorker::Ping { n: 1 });
    worker.wait(|m, _| (*m == FromWorker::Pong { n: 1 }).then_some(()));
    assert!(worker.finish().success());
}

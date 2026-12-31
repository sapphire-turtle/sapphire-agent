//! Still pictures of all the avatar can do, for whoever makes one.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use bevy::app::App;
use image::RgbaImage;
use sapphire_agent_core::render::{
    AudioTag, DisplayMode, FrameFormat, Framing, FromWorker, ToWorker, ViewSpec,
};
use sapphire_agent_core::{AvatarCaps, SPRITE_EXPRESSIONS};

use crate::cues::Cues;
use crate::io::Outbox;
use crate::{Options, app, probe};

const FACE: u32 = 1;
const FULL: u32 = 2;
/// The moments of an action to show, of its length.
const MOMENTS: [f32; 3] = [0.25, 0.5, 0.75];
/// How long the character takes to come to rest.
const REST: Duration = Duration::from_secs(1);
/// How long an avatar may load, or a frame take.
const TIMEOUT: Duration = Duration::from_secs(60);

fn spec(view: u32, mode: DisplayMode) -> ViewSpec {
    let (width, height, framing) = match view {
        FACE => (640, 480, Framing::Face),
        _ => (600, 900, Framing::Full),
    };
    ViewSpec {
        width,
        height,
        framing,
        mode,
        background: None,
        max_fps: 60,
        format: FrameFormat::RgbaLz4,
        revert_secs: 30,
    }
}

/// The pictures of the avatar holding still: their names, views and cues.
fn stills(caps: &AvatarCaps) -> Vec<(String, u32, Cues)> {
    let mut stills = vec![("face-neutral".to_owned(), FACE, Cues::default())];
    for name in SPRITE_EXPRESSIONS {
        if caps.expressions.iter().any(|e| e == name) {
            let cues = Cues {
                emotions: [(name, 1.0)].into(),
                shares: [(name, 1.0)].into(),
                ..Cues::default()
            };
            stills.push((format!("face-{name}"), FACE, cues));
        }
    }
    let blink = Cues {
        blink: 1.0,
        ..Cues::default()
    };
    let mouth = Cues {
        mouth: 1.0,
        ..Cues::default()
    };
    stills.push(("face-blink".into(), FACE, blink));
    stills.push(("face-mouth".into(), FACE, mouth));
    stills.push(("full-neutral".into(), FULL, Cues::default()));
    for pose in &caps.poses {
        let cues = Cues {
            pose: Some(pose.clone()),
            ..Cues::default()
        };
        stills.push((format!("full-pose-{}", plain(pose)), FULL, cues));
    }
    stills
}

/// A name from the avatar's config as part of a file name.
fn plain(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect()
}

fn moment_name(action: &str, moment: f32) -> String {
    format!("full-action-{}-{moment:.2}.png", plain(action))
}

/// The files a snapshot of such an avatar writes.
#[cfg(test)]
fn names(caps: &AvatarCaps) -> Vec<String> {
    let stills = stills(caps).into_iter().map(|(name, ..)| name + ".png");
    let actions = caps.actions.iter();
    let moments = actions.flat_map(|action| MOMENTS.map(|at| moment_name(action, at)));
    stills.chain(moments).collect()
}

/// The whole picture of a view from one of its frames, with straight alpha.
fn unpack(size: (u32, u32), rect: [u32; 4], payload: &[u8]) -> anyhow::Result<RgbaImage> {
    let mut picture = RgbaImage::new(size.0, size.1);
    let [x, y, width, height] = rect;
    if width > 0 {
        let px = lz4_flex::decompress_size_prepended(payload)?;
        let part = RgbaImage::from_raw(width, height, px).context("a frame of the wrong size")?;
        for (at_x, at_y, px) in part.enumerate_pixels() {
            let [r, g, b, a] = px.0;
            let alpha = u32::from(a).max(1);
            let straight = |c: u8| ((u32::from(c) * 255 + alpha / 2) / alpha).min(255) as u8;
            let straight = [straight(r), straight(g), straight(b), a];
            picture.put_pixel(x + at_x, y + at_y, image::Rgba(straight));
        }
    }
    Ok(picture)
}

/// The avatar in front of the camera.
struct Studio {
    app: App,
    outbox: Arc<Outbox>,
    mode: DisplayMode,
    /// Counts the frames asked for.
    asked: u32,
}

impl Studio {
    fn tick(&mut self) -> anyhow::Result<()> {
        self.app.update();
        anyhow::ensure!(self.app.should_exit().is_none(), "the renderer stopped");
        std::thread::sleep(Duration::from_millis(2));
        Ok(())
    }

    fn wait(&mut self, time: Duration) -> anyhow::Result<()> {
        let end = Instant::now() + time;
        while Instant::now() < end {
            self.tick()?;
        }
        Ok(())
    }

    /// Open a view and wait for the avatar in it.
    fn open(&mut self, view: u32) -> anyhow::Result<AvatarCaps> {
        let spec = spec(view, self.mode);
        app::post(&mut self.app, ToWorker::Open { view, spec });
        let end = Instant::now() + TIMEOUT + REST;
        while Instant::now() < end {
            self.tick()?;
            while let Some(out) = self.outbox.next() {
                match out.message {
                    FromWorker::Loaded { caps, .. } => {
                        app::hold(&mut self.app, view, Cues::default());
                        return Ok(caps);
                    }
                    FromWorker::ViewError { reason, .. } => bail!("{reason}"),
                    _ => {}
                }
            }
        }
        bail!("the avatar did not load in time")
    }

    /// The view's picture with these cues.
    fn shoot(&mut self, view: u32, cues: Cues) -> anyhow::Result<RgbaImage> {
        self.asked += 1;
        let tag = Some(AudioTag {
            reply: self.asked,
            sample: 0,
        });
        app::hold(&mut self.app, view, Cues { tag, ..cues });
        let end = Instant::now() + TIMEOUT;
        while Instant::now() < end {
            self.tick()?;
            while let Some(out) = self.outbox.next() {
                match out.message {
                    FromWorker::Frame {
                        view: v,
                        rect,
                        tag: t,
                        ..
                    } if v == view && t == tag => {
                        let spec = spec(view, self.mode);
                        return unpack((spec.width, spec.height), rect, &out.payload);
                    }
                    _ => {}
                }
            }
        }
        bail!("no picture came back")
    }
}

/// Write a picture of each thing the avatar can do to the folder `out`, and
/// say where they are.
pub fn snapshot(options: Options, mode: DisplayMode, out: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let options = options.absolute()?;
    probe::adapter(options.allow_software).map_err(anyhow::Error::msg)?;
    std::fs::create_dir_all(out).with_context(|| format!("{}", out.display()))?;
    let outbox = Arc::new(Outbox::default());
    let mut app = app::build(&options, outbox.clone());
    app::start(&mut app);
    let mut studio = Studio {
        app,
        outbox,
        mode,
        asked: 0,
    };
    let caps = studio.open(FACE)?;
    studio.open(FULL)?;
    studio.wait(REST)?;

    let mut written = Vec::new();
    let mut save = |name: String, picture: RgbaImage| -> anyhow::Result<()> {
        let path = out.join(name);
        picture
            .save(&path)
            .with_context(|| format!("{}", path.display()))?;
        written.push(path);
        Ok(())
    };
    for (name, view, cues) in stills(&caps) {
        save(name + ".png", studio.shoot(view, cues)?)?;
    }
    for action in &caps.actions {
        let length = app::action_length(&mut studio.app, FULL, action).min(TIMEOUT);
        let start = Instant::now();
        let mut cues = Cues {
            action: Some(action.clone()),
            ..Cues::default()
        };
        for moment in MOMENTS {
            app::hold(&mut studio.app, FULL, std::mem::take(&mut cues));
            studio
                .wait((start + length.mul_f32(moment)).saturating_duration_since(Instant::now()))?;
            save(
                moment_name(action, moment),
                studio.shoot(FULL, Cues::default())?,
            )?;
        }
        // An action that starts before the last one ended is ignored.
        studio.wait((start + length).saturating_duration_since(Instant::now()) + REST)?;
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_names() {
        let strings = |of: &[&str]| of.iter().map(|s| s.to_string()).collect();
        let caps = AvatarCaps {
            expressions: strings(&["neutral", "happy"]),
            actions: strings(&["wave"]),
            poses: Vec::new(),
        };
        assert_eq!(
            names(&caps),
            [
                "face-neutral.png",
                "face-happy.png",
                "face-blink.png",
                "face-mouth.png",
                "full-neutral.png",
                "full-action-wave-0.25.png",
                "full-action-wave-0.50.png",
                "full-action-wave-0.75.png",
            ]
        );
        let caps = AvatarCaps {
            poses: strings(&["../sit"]),
            ..Default::default()
        };
        assert_eq!(names(&caps).last().unwrap(), "full-pose-.._sit.png");
    }

    #[test]
    fn a_frame_becomes_a_whole_picture_with_straight_alpha() {
        let px = [100, 50, 0, 128, 9, 8, 7, 255];
        let payload = lz4_flex::compress_prepend_size(&px);
        let picture = unpack((3, 2), [1, 1, 2, 1], &payload).unwrap();
        assert_eq!(picture.get_pixel(0, 1).0, [0; 4]);
        assert_eq!(picture.get_pixel(1, 1).0, [199, 100, 0, 128]);
        assert_eq!(picture.get_pixel(2, 1).0, [9, 8, 7, 255]);
    }
}

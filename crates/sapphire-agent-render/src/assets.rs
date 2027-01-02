//! How bevy reads the avatar's files.
//!
//! Every path starts with a folder that is not there: `g3/vrm/model.vrm` is
//! `vrm/model.vrm` as it was asked for the third time. bevy keeps what it
//! loaded under its path, so a new number after a change loads the new file
//! while the old one stays on show. [`STANDING`] is made here.

use std::path::{Path, PathBuf};

use bevy::app::App;
use bevy::asset::io::{
    AssetReader, AssetReaderError, AssetSourceBuilder, AssetSourceId, PathStream, Reader, VecReader,
};
use bevy::asset::{AssetApp as _, AssetPath};

const SOURCE: &str = "avatar";
/// The clip a model without an idle animation plays.
const STANDING: &str = "standing.vrma";

/// Add the source. Before `AssetPlugin`, which takes none after.
pub(crate) fn register(app: &mut App, dir: PathBuf) {
    app.register_asset_source(
        AssetSourceId::from(SOURCE),
        AssetSourceBuilder::new(move || Box::new(AvatarReader { dir: dir.clone() })),
    );
}

/// The asset path of a file of the avatar, as asked for in `generation`.
pub(crate) fn path(generation: u32, file: &str) -> AssetPath<'static> {
    // Not parsed, so a `#` in a name is no label.
    AssetPath::from(PathBuf::from(format!("g{generation}")).join(file)).with_source(SOURCE)
}

pub(crate) fn standing() -> AssetPath<'static> {
    AssetPath::from(PathBuf::from("made").join(STANDING)).with_source(SOURCE)
}

struct AvatarReader {
    dir: PathBuf,
}

impl AvatarReader {
    fn bytes(&self, path: &Path) -> Result<Vec<u8>, AssetReaderError> {
        if path == Path::new("made").join(STANDING) {
            return Ok(crate::glb::standing());
        }
        let file: PathBuf = path.components().skip(1).collect();
        let file = self.dir.join(file);
        match std::fs::read(&file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Err(AssetReaderError::NotFound(file))
            }
            read => Ok(read?),
        }
    }
}

impl AssetReader for AvatarReader {
    async fn read<'a>(&'a self, path: &'a Path) -> Result<impl Reader + 'a, AssetReaderError> {
        self.bytes(path).map(VecReader::new)
    }

    async fn read_meta<'a>(&'a self, path: &'a Path) -> Result<impl Reader + 'a, AssetReaderError> {
        Err::<VecReader, _>(AssetReaderError::NotFound(path.to_owned()))
    }

    async fn read_directory<'a>(
        &'a self,
        path: &'a Path,
    ) -> Result<Box<PathStream>, AssetReaderError> {
        Err(AssetReaderError::NotFound(path.to_owned()))
    }

    async fn is_directory<'a>(&'a self, _: &'a Path) -> Result<bool, AssetReaderError> {
        Ok(false)
    }
}

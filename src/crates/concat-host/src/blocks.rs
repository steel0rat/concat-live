// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Concat Live contributors

//! Portable montage blocks. The native document carries the edit and the
//! manifest pins precisely the files and packages required to play it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use concat_doc::{
    commands::blocks::{self, Block},
    model::Model,
};
use concat_effects::Catalogue;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

const VERSION: u32 = 1;
const MANIFEST: &str = "block.json";
const ASSETS: &str = "assets";
static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

/// A saved block as the library presents it.
#[derive(Clone, Debug)]
pub struct Card {
    /// The ID of its managed bundle.
    pub id: String,
    /// The user-assigned name.
    pub name: String,
    /// The number of native clips this placement will add.
    pub clips: usize,
    /// The span of the selected clips, including gaps.
    pub seconds: f64,
}

/// Why a library operation could not be completed.
#[derive(Debug)]
pub enum Error {
    /// The library needs a name for this block.
    EmptyName,
    /// The bundle format or its asset references are invalid.
    InvalidBundle,
    /// A filesystem operation failed.
    File(String),
    /// An asset which the block needs is missing or was changed.
    DamagedAsset(String),
    /// The catalogue does not have a dependency of this block.
    MissingEffect(String),
    /// The installed package could render a different result.
    DifferentEffect {
        /// The catalogue ID.
        id: String,
        /// The version used when the block was saved.
        expected: u32,
        /// The version available now.
        installed: u32,
    },
    /// The native document or its placement is invalid.
    Model(blocks::Error),
}

impl From<blocks::Error> for Error {
    fn from(error: blocks::Error) -> Self {
        Self::Model(error)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    version: u32,
    name: String,
    document: Value,
    assets: BTreeMap<String, String>,
    effects: BTreeMap<String, u32>,
}

/// Files copied for a project edit stay owned by this value until the
/// editor accepts the whole block. Refusing the edit drops this copy.
pub struct PreparedBlock {
    block: Block,
    files: Option<NewDirectory>,
}

impl PreparedBlock {
    /// The native snapshot with the destination’s local file paths.
    pub fn block(&self) -> &Block {
        &self.block
    }

    /// Keep the files after a successful edit so Redo can reuse them.
    pub fn keep(mut self) {
        if let Some(files) = self.files.take() {
            files.keep();
        }
    }
}

/// Populate the library from fully published bundles.
pub fn list(config: &Path) -> Vec<Card> {
    let Ok(entries) = fs::read_dir(library(config)) else {
        return Vec::new();
    };
    let mut cards: Vec<_> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let id = entry.file_name().into_string().ok()?;
            let (manifest, block) = read(config, &id).ok()?;
            Some(card(id, manifest.name, &block))
        })
        .collect();
    cards.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then(a.id.cmp(&b.id))
    });
    cards
}

/// Copy only the files of this fragment and publish its manifest last.
pub fn save(
    config: &Path,
    source_project: &Path,
    name: &str,
    mut block: Block,
    catalogue: &Catalogue,
) -> Result<Card, Error> {
    let name = name.trim();
    if name.is_empty() {
        return Err(Error::EmptyName);
    }
    let effects = effect_versions(&block, catalogue)?;
    block.map_files::<Error>(|path| {
        let resolved = source_project.join(path.as_str());
        if !resolved.is_file() {
            return Err(Error::DamagedAsset(file_name(path)));
        }
        *path = resolved.to_str().ok_or(Error::InvalidBundle)?.to_owned();
        Ok(())
    })?;
    let folder = NewDirectory::create(&library(config))?;
    let assets_dir = folder.path.join(ASSETS);
    fs::create_dir(&assets_dir).map_err(|error| file_error(&assets_dir, error))?;
    let mut paths = HashMap::<String, String>::new();
    let mut assets = BTreeMap::new();
    block.map_files::<Error>(|source| {
        if let Some(relative) = paths.get(source) {
            source.clone_from(relative);
            return Ok(());
        }
        let index = assets.len();
        let relative = crate::templates::bundle_file(&assets_dir, &format!("asset{index}"), source)
            .map_err(Error::File)?;
        assets.insert(relative.clone(), digest(&folder.path.join(&relative))?);
        paths.insert(source.clone(), relative.clone());
        *source = relative;
        Ok(())
    })?;
    let manifest = Manifest {
        version: VERSION,
        name: name.to_owned(),
        document: block.document(),
        assets,
        effects,
    };
    let bytes = serde_json::to_vec_pretty(&manifest).map_err(|_| Error::InvalidBundle)?;
    let pending = folder.path.join(".block.json.new");
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&pending)
        .map_err(|error| file_error(&pending, error))?;
    output
        .write_all(&bytes)
        .and_then(|()| output.sync_all())
        .map_err(|error| file_error(&pending, error))?;
    drop(output);
    fs::rename(&pending, folder.path.join(MANIFEST))
        .map_err(|error| file_error(&pending, error))?;
    let result = card(folder.id.clone(), name.to_owned(), &block);
    folder.keep();
    Ok(result)
}

/// Check the saved dependencies and copy the assets into the destination project.
pub fn prepare(
    config: &Path,
    id: &str,
    destination: &Path,
    project: &Model,
    catalogue: &Catalogue,
) -> Result<PreparedBlock, Error> {
    let (manifest, mut block) = read(config, id)?;
    let installed = effect_versions(&block, catalogue)?;
    if installed.keys().ne(manifest.effects.keys()) {
        return Err(Error::InvalidBundle);
    }
    for (effect, expected) in &manifest.effects {
        let observed = installed[effect];
        if observed != *expected {
            return Err(Error::DifferentEffect {
                id: effect.clone(),
                expected: *expected,
                installed: observed,
            });
        }
    }

    let root = library(config).join(id);
    for (relative, expected) in &manifest.assets {
        let original = asset_path(&root, relative)?;
        if digest(&original)? != *expected {
            return Err(Error::DamagedAsset(file_name(relative)));
        }
    }
    let mut copies = existing_fonts(&block, &manifest.assets, project)?;

    let references: BTreeSet<_> = block.files().map(str::to_owned).collect();
    let outstanding = references
        .iter()
        .any(|relative| !copies.contains_key(relative));
    let files = outstanding
        .then(|| NewDirectory::create(&destination.join(ASSETS).join("blocks")))
        .transpose()?;
    if let Some(folder) = &files {
        for relative in references {
            if copies.contains_key(&relative) {
                continue;
            }
            let original = asset_path(&root, &relative)?;
            let copy = folder
                .path
                .join(original.file_name().ok_or(Error::InvalidBundle)?);
            fs::copy(&original, &copy).map_err(|error| file_error(&copy, error))?;
            if digest(&copy)? != manifest.assets[&relative] {
                return Err(Error::DamagedAsset(file_name(&relative)));
            }
            copies.insert(
                relative,
                copy.to_str().ok_or(Error::InvalidBundle)?.to_owned(),
            );
        }
    }
    block.map_files::<Error>(|path| {
        path.clone_from(copies.get(path).ok_or(Error::InvalidBundle)?);
        Ok(())
    })?;
    Ok(PreparedBlock { block, files })
}

fn existing_fonts(
    block: &Block,
    assets: &BTreeMap<String, String>,
    project: &Model,
) -> Result<HashMap<String, String>, Error> {
    let mut found = HashMap::new();
    for font in &project.fonts {
        let mut saved = block
            .model()
            .fonts
            .iter()
            .filter(|other| blocks::font_family(&other.family) == blocks::font_family(&font.family))
            .peekable();
        if saved.peek().is_none() {
            continue;
        }
        let fingerprint = digest(Path::new(&font.path))?;
        let matching = saved
            .find(|other| assets[&other.path] == fingerprint)
            .ok_or_else(|| Error::Model(blocks::Error::FontConflict(font.family.clone())))?;
        if found
            .insert(matching.path.clone(), font.path.clone())
            .is_some()
        {
            return Err(Error::Model(blocks::Error::FontConflict(
                font.family.clone(),
            )));
        }
    }
    Ok(found)
}

fn read(config: &Path, id: &str) -> Result<(Manifest, Block), Error> {
    if !id.strip_prefix("block-").is_some_and(|suffix| {
        !suffix.is_empty()
            && suffix
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b'-')
    }) {
        return Err(Error::InvalidBundle);
    }
    let root = library(config).join(id);
    if !fs::symlink_metadata(&root).is_ok_and(|metadata| metadata.file_type().is_dir()) {
        return Err(Error::InvalidBundle);
    }
    let path = root.join(MANIFEST);
    if !fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_file()) {
        return Err(Error::InvalidBundle);
    }
    let bytes = fs::read(&path).map_err(|error| file_error(&path, error))?;
    let manifest: Manifest = serde_json::from_slice(&bytes).map_err(|_| Error::InvalidBundle)?;
    if manifest.version != VERSION || manifest.name.trim().is_empty() {
        return Err(Error::InvalidBundle);
    }
    let block = if concat_import::is_earlier_edit(&manifest.document) {
        let (document, _) = concat_import::import_project(&manifest.document.to_string())
            .map_err(|_| Error::InvalidBundle)?;
        Block::from_project(&document)?
    } else {
        Block::from_document(&manifest.document)?
    };
    let references: BTreeSet<_> = block.files().collect();
    if references
        .into_iter()
        .ne(manifest.assets.keys().map(String::as_str))
    {
        return Err(Error::InvalidBundle);
    }
    Ok((manifest, block))
}

fn effect_versions(block: &Block, catalogue: &Catalogue) -> Result<BTreeMap<String, u32>, Error> {
    block
        .effects()
        .into_iter()
        .map(|id| {
            let version = catalogue
                .get(id)
                .ok_or_else(|| Error::MissingEffect(id.to_owned()))?
                .manifest
                .effect
                .version;
            Ok((id.to_owned(), version))
        })
        .collect()
}

fn asset_path(root: &Path, relative: &str) -> Result<PathBuf, Error> {
    let mut parts = Path::new(relative).components();
    let (Some(Component::Normal(folder)), Some(Component::Normal(file)), None) =
        (parts.next(), parts.next(), parts.next())
    else {
        return Err(Error::InvalidBundle);
    };
    if folder != ASSETS {
        return Err(Error::InvalidBundle);
    }
    let assets = root.join(folder);
    let path = assets.join(file);
    if !fs::symlink_metadata(&assets).is_ok_and(|metadata| metadata.file_type().is_dir())
        || !fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_file())
    {
        return Err(Error::DamagedAsset(file_name(relative)));
    }
    Ok(path)
}

fn card(id: String, name: String, block: &Block) -> Card {
    Card {
        id,
        name,
        clips: block.clip_count(),
        seconds: block.span(),
    }
}

fn library(config: &Path) -> PathBuf {
    config.join("montage-blocks")
}

fn file_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn file_error(path: &Path, error: io::Error) -> Error {
    Error::File(format!("{}: {error}", path.display()))
}

fn digest(path: &Path) -> Result<String, Error> {
    let mut file = File::open(path).map_err(|error| file_error(path, error))?;
    let mut digest = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = file
            .read(&mut buffer)
            .map_err(|error| file_error(path, error))?;
        if count == 0 {
            return Ok(format!("{:x}", digest.finalize()));
        }
        digest.update(&buffer[..count]);
    }
}

struct NewDirectory {
    path: PathBuf,
    id: String,
    kept: bool,
}

impl NewDirectory {
    fn create(parent: &Path) -> Result<Self, Error> {
        fs::create_dir_all(parent).map_err(|error| file_error(parent, error))?;
        let process = std::process::id();
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros();
        loop {
            let sequence = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
            let id = format!("block-{time}-{process}-{sequence}");
            let path = parent.join(&id);
            match fs::create_dir(&path) {
                Ok(()) => {
                    return Ok(Self {
                        path,
                        id,
                        kept: false,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(file_error(&path, error)),
            }
        }
    }

    fn keep(mut self) {
        self.kept = true;
    }
}

impl Drop for NewDirectory {
    fn drop(&mut self) {
        if !self.kept {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use concat_doc::{
        Document, Tick,
        commands::Command,
        model::{Content, Frame, ItemId},
    };
    use serde_json::json;

    use crate::session::{ProjectSettings, Session};

    use super::*;

    fn earlier_project(path: &str, with_effect: bool) -> Value {
        let effects = if with_effect {
            json!([{"id": "example.uninstalled"}])
        } else {
            json!([])
        };
        json!({
            "concat": "0.2.12",
            "version": 1,
            "activeTimelineId": "TL1",
            "timelines": [{
                "id": "TL1",
                "name": "Timeline 1",
                "tracks": [{"id": "T2"}],
                "clips": [{
                    "id": "c3",
                    "trackId": "T2",
                    "kind": "video",
                    "mediaId": "m1",
                    "name": "Animated take",
                    "start": 9.0,
                    "duration": 2.5,
                    "sourceStart": 1.25,
                    "keys": [{"property": "scale", "at": 0.25, "value": 1.75}],
                    "videoEffects": effects,
                }],
            }],
            "media": [
                {"id": "m1", "path": path, "name": "Take", "kind": "video"},
                {"id": "m2", "path": "outside.wav", "name": "Excluded", "kind": "audio"},
            ],
        })
    }

    fn source(directory: &Path) -> (Document<Model>, ItemId) {
        fs::create_dir(directory).unwrap();
        fs::write(directory.join("take.mov"), b"material to preserve").unwrap();
        fs::write(
            directory.join("outside.wav"),
            b"material outside the selection",
        )
        .unwrap();
        imported_source(&earlier_project("take.mov", false))
    }

    fn imported_source(earlier: &Value) -> (Document<Model>, ItemId) {
        let imported = concat_import::import(&earlier.to_string()).unwrap();
        (
            imported.document,
            imported.items[&("TL1".into(), "c3".into())],
        )
    }

    fn destination_editor(destination: &Path) -> Session {
        Session::open(
            destination.to_str().unwrap(),
            ProjectSettings {
                name: "Destination".into(),
                frame: Frame::hd(),
            },
        )
        .unwrap()
    }

    #[test]
    fn file_survives_moved_source_and_one_undo_removes_the_block() {
        let workspace = tempfile::tempdir().unwrap();
        let source_dir = workspace.path().join("source");
        let (project, selected) = source(&source_dir);
        let block = Block::capture(&project, &[selected]).unwrap();
        let config = workspace.path().join("config");
        let catalogue = Catalogue::new();
        let saved = save(&config, &source_dir, "Clip block", block, &catalogue).unwrap();
        let bundle = library(&config).join(&saved.id);
        assert_eq!(fs::read_dir(bundle.join(ASSETS)).unwrap().count(), 1);
        assert_eq!(list(&config).len(), 1);
        fs::rename(&source_dir, workspace.path().join("relocated")).unwrap();

        let destination = workspace.path().join("destination");
        let mut editor = destination_editor(&destination);
        let before = editor.document();
        let prepared = prepare(&config, &saved.id, &destination, &before, &catalogue).unwrap();
        let start = Tick::from_display_seconds(3.5).unwrap();
        let edit = editor
            .apply(&Command::InsertBlock {
                block: Box::new(prepared.block().clone()),
                start,
            })
            .unwrap();
        prepared.keep();
        assert!(edit.changes.is_some());
        let after = editor.document();
        assert_eq!(after.lanes.len(), before.lanes.len() + 1);
        let inserted_id = edit.applied.created.unwrap().typed::<ItemId>().unwrap();
        let inserted = after.items.get(inserted_id).unwrap();
        let original = project.items.get(selected).unwrap();
        assert_eq!(inserted.start, start);
        assert_eq!(inserted.len, original.len);
        assert_eq!(inserted.offset, original.offset);
        assert_eq!(inserted.picture.scale, original.picture.scale);
        let Content::Media(cut) = &inserted.content else {
            panic!("the inserted item should still use the packaged media");
        };
        let file = PathBuf::from(&after.media.get(cut.media).unwrap().path);
        assert!(file.starts_with(&destination));
        assert_eq!(fs::read(&file).unwrap(), b"material to preserve");

        editor.undo().unwrap();
        assert_eq!(*editor.document(), *before);
        assert!(!editor.can_undo());
        editor.redo().unwrap();
        assert_eq!(*editor.document(), *after);
        assert!(file.is_file());
    }

    #[test]
    fn missing_effect_and_modified_asset_are_refused_before_destination_writes() {
        let workspace = tempfile::tempdir().unwrap();
        let source_dir = workspace.path().join("source");
        let (project, selected) = source(&source_dir);
        let config = workspace.path().join("config");
        let catalogue = Catalogue::new();
        let (with_effect, effect_item) = imported_source(&earlier_project("take.mov", true));
        let block = Block::capture(&with_effect, &[effect_item]).unwrap();
        assert!(
            matches!(save(&config, &source_dir, "Needs effect", block, &catalogue), Err(Error::MissingEffect(id)) if id == "example.uninstalled")
        );
        assert!(!config.exists());

        let block = Block::capture(&project, &[selected]).unwrap();
        let saved = save(&config, &source_dir, "Clip block", block, &catalogue).unwrap();
        let assets = library(&config).join(&saved.id).join(ASSETS);
        let stored = fs::read_dir(&assets)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        fs::write(&stored, b"changed bytes").unwrap();
        let destination = workspace.path().join("destination");
        assert!(matches!(
            prepare(
                &config,
                &saved.id,
                &destination,
                &destination_editor(&destination).document(),
                &catalogue
            ),
            Err(Error::DamagedAsset(_))
        ));
        assert!(!destination.exists());
    }

    #[test]
    fn a_bundle_saved_with_the_earlier_document_is_still_available() {
        let workspace = tempfile::tempdir().unwrap();
        let config = workspace.path();
        let id = "block-1";
        let root = library(config).join(id);
        fs::create_dir_all(root.join(ASSETS)).unwrap();
        let relative = "assets/asset0.mov";
        let asset = root.join(relative);
        fs::write(&asset, b"from an earlier release").unwrap();
        let mut document = earlier_project(relative, false);
        document["media"].as_array_mut().unwrap().truncate(1);
        document["timelines"][0]["clips"][0]["start"] = json!(0.0);
        let manifest = Manifest {
            version: VERSION,
            name: "Earlier block".into(),
            document,
            assets: BTreeMap::from([(relative.into(), digest(&asset).unwrap())]),
            effects: BTreeMap::new(),
        };
        fs::write(root.join(MANIFEST), serde_json::to_vec(&manifest).unwrap()).unwrap();

        let cards = list(config);
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].name, "Earlier block");
        assert_eq!(cards[0].clips, 1);
        assert_eq!(cards[0].seconds, 2.5);
        let destination = workspace.path().join("destination");
        let editor = destination_editor(&destination);
        let prepared = prepare(
            config,
            id,
            &destination,
            &editor.document(),
            &Catalogue::new(),
        )
        .expect("an earlier bundle still inserts");
        let copy = PathBuf::from(prepared.block().files().next().unwrap());
        assert!(copy.starts_with(destination));
        assert_eq!(fs::read(copy).unwrap(), b"from an earlier release");
    }
}

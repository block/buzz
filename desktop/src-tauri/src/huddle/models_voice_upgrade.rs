use super::*;
use crate::huddle::tts_voice_registry::POCKET_VOICES;

const PRESET_VOICE_TTS_MODEL_VERSION: &str = "4";

fn is_embedded_voice_file(filename: &str) -> bool {
    POCKET_VOICES
        .iter()
        .any(|voice| voice.bytes.is_some() && voice.reference_file == filename)
}

/// Add the official VCTK presets to an otherwise-ready v4 install.
///
/// Model artifacts and Mary already exist in v4. The manifest is written last,
/// so interruption leaves v4 intact and the next launch retries.
pub(super) fn install_vctk_presets_into_v4_model(models_dir: &Path) -> Result<(), String> {
    let model_dir = models_dir.join(TTS_MODEL_DIR_NAME);
    let manifest_path = model_dir.join(MANIFEST_FILENAME);
    let version = match std::fs::read_to_string(&manifest_path) {
        Ok(version) => version,
        Err(_) => return Ok(()),
    };
    if version.trim() != PRESET_VOICE_TTS_MODEL_VERSION {
        return Ok(());
    }
    if !TTS_EXPECTED_FILES
        .iter()
        .filter(|filename| !is_embedded_voice_file(filename))
        .all(|filename| model_dir.join(filename).is_file())
    {
        return Ok(());
    }

    for voice in POCKET_VOICES {
        let Some(bytes) = voice.bytes else {
            continue;
        };
        std::fs::write(model_dir.join(voice.reference_file), bytes)
            .map_err(|error| format!("write bundled {} voice: {error}", voice.display_name))?;
    }
    let retired_marius = model_dir.join("marius.wav");
    if retired_marius.is_file() {
        std::fs::remove_file(retired_marius)
            .map_err(|error| format!("remove retired Marius voice: {error}"))?;
    }
    std::fs::write(manifest_path, TTS_MODEL_VERSION)
        .map_err(|error| format!("update Pocket model manifest: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v4_install_adds_presets_without_redownloading_models() {
        let temp = tempfile::tempdir().expect("tempdir");
        let model_dir = temp.path().join(TTS_MODEL_DIR_NAME);
        std::fs::create_dir_all(&model_dir).expect("create model dir");
        for file in TTS_EXPECTED_FILES
            .iter()
            .filter(|filename| !is_embedded_voice_file(filename))
        {
            std::fs::write(model_dir.join(file), b"existing").expect("write prior file");
        }
        std::fs::write(
            model_dir.join(MANIFEST_FILENAME),
            PRESET_VOICE_TTS_MODEL_VERSION,
        )
        .expect("write prior manifest");
        std::fs::write(model_dir.join("marius.wav"), b"retired").expect("write retired voice");

        install_vctk_presets_into_v4_model(temp.path()).expect("in-place upgrade");

        for voice in POCKET_VOICES {
            if let Some(bytes) = voice.bytes {
                assert_eq!(
                    std::fs::read(model_dir.join(voice.reference_file))
                        .expect("bundled voice installed"),
                    bytes
                );
            }
        }
        assert_eq!(
            std::fs::read_to_string(model_dir.join(MANIFEST_FILENAME)).expect("updated manifest"),
            TTS_MODEL_VERSION
        );
        assert!(!model_dir.join("marius.wav").exists());
        assert!(
            ModelSlot::new(TTS_MODEL_DIR_NAME, TTS_EXPECTED_FILES, TTS_MODEL_VERSION)
                .is_ready(temp.path())
        );
    }
}

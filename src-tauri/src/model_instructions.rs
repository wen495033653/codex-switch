use crate::{
    atomic_file::write_file_atomically,
    codex_config::read_root_config,
    paths::{codex_dir, ensure_parent_dir},
};
use serde_json::{Map, Value};
use std::{
    fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
};
use tauri::{path::BaseDirectory, AppHandle, Manager};

pub(crate) const FILE_NAME: &str = "gpt-unrestricted.md";
pub(crate) const CONFIG_KEY: &str = "model_instructions_file";
const SETTING_KEY: &str = "codex_model_instructions_enabled";

pub(crate) fn configured_model_instructions_file() -> Result<Option<String>, String> {
    Ok(configured_model_instructions_file_in_root(
        &read_root_config()?,
    ))
}

fn configured_model_instructions_file_in_root(root: &Map<String, Value>) -> Option<String> {
    root.get(CONFIG_KEY)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

pub(crate) fn apply_codex_model_instructions_state_to_settings(
    settings: Value,
) -> Result<Value, String> {
    let enabled = configured_model_instructions_file()?.is_some();
    Ok(apply_model_instructions_enabled_state(settings, enabled))
}

fn apply_model_instructions_enabled_state(mut settings: Value, enabled: bool) -> Value {
    if let Some(settings) = settings.as_object_mut() {
        settings.insert(SETTING_KEY.to_string(), Value::Bool(enabled));
    }
    settings
}

#[derive(Debug)]
pub(crate) enum ModelInstructionsPreparation {
    Confirmation {
        path: String,
        exists: bool,
        backup_path: Option<String>,
    },
    Ready {
        path: String,
        backup_path: Option<String>,
    },
}

pub(crate) fn prepare_model_instructions_for_enable(
    app: &AppHandle,
    overwrite_local: Option<bool>,
) -> Result<ModelInstructionsPreparation, String> {
    prepare_model_instructions_file(&user_model_instructions_file()?, overwrite_local, || {
        bundled_model_instructions_file(app)
    })
}

fn prepare_model_instructions_file(
    target: &Path,
    overwrite_local: Option<bool>,
    source: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<ModelInstructionsPreparation, String> {
    let exists = match fs::metadata(target) {
        Ok(metadata) if metadata.is_file() => true,
        Ok(_) => return Err(format!("模型指令路径不是文件: {}", target.display())),
        Err(err) if err.kind() == ErrorKind::NotFound => false,
        Err(err) => {
            return Err(format!(
                "读取模型指令文件状态失败 {}: {err}",
                target.display()
            ))
        }
    };
    let path = path_for_config(target);
    if overwrite_local.is_none() {
        let backup_path = exists.then(|| path_for_config(&backup_model_instructions_path(target)));
        return Ok(ModelInstructionsPreparation::Confirmation {
            path,
            exists,
            backup_path,
        });
    }
    let backup_path = if exists && overwrite_local == Some(true) {
        Some(path_for_config(&replace_model_instructions_file(
            &source()?,
            target,
        )?))
    } else {
        initialize_model_instructions_file(target, source)?;
        None
    };
    Ok(ModelInstructionsPreparation::Ready { path, backup_path })
}

fn backup_model_instructions_path(target: &Path) -> PathBuf {
    let file_name = target
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or(FILE_NAME);
    target.with_file_name(format!("{file_name}.bak"))
}

fn replace_model_instructions_file(source: &Path, target: &Path) -> Result<PathBuf, String> {
    let replacement = fs::read(source)
        .map_err(|err| format!("读取模型指令资源失败 {}: {err}", source.display()))?;
    let original = fs::read(target)
        .map_err(|err| format!("读取本地模型指令失败 {}: {err}", target.display()))?;
    let backup = backup_model_instructions_path(target);
    write_file_atomically(&backup, &original).map_err(|err| {
        format!(
            "写入模型指令备份失败 {}: {err}；本地文件未覆盖",
            backup.display()
        )
    })?;
    // Written beside the target and renamed over it, so a failed write leaves the local file as
    // it was; the .bak backup above stays either way.
    write_file_atomically(target, &replacement).map_err(|err| {
        format!(
            "覆盖模型指令失败（本地文件未改动）: {err}；备份: {}",
            backup.display()
        )
    })?;
    Ok(backup)
}

fn bundled_model_instructions_file(app: &AppHandle) -> Result<PathBuf, String> {
    let mut candidates = Vec::new();
    if let Ok(resource_path) = app.path().resolve(FILE_NAME, BaseDirectory::Resource) {
        push_unique_path(&mut candidates, resource_path);
    }

    if cfg!(debug_assertions) {
        push_unique_path(&mut candidates, dev_resource_path());
    }

    for source in &candidates {
        if source.exists() {
            return Ok(source.clone());
        }
    }

    let checked = candidates
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    Err(format!(
        "模型指令文件不存在，已检查 {checked}；请确认 resources/{FILE_NAME} 已随应用打包"
    ))
}

fn user_model_instructions_file() -> Result<PathBuf, String> {
    Ok(model_instructions_file_in_codex_home(&codex_dir()?))
}

fn model_instructions_file_in_codex_home(codex_home: &Path) -> PathBuf {
    codex_home.join(FILE_NAME)
}

// 用户文件是权威来源；安装包资源只用于首次初始化，不能覆盖用户更新。
fn initialize_model_instructions_file(
    target: &Path,
    source: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<(), String> {
    match fs::metadata(target) {
        Ok(metadata) if metadata.is_file() => return Ok(()),
        Ok(_) => return Err(format!("模型指令路径不是文件: {}", target.display())),
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => {
            return Err(format!(
                "读取模型指令文件状态失败 {}: {err}",
                target.display()
            ))
        }
    }
    let source = source()?;
    let mut input = fs::File::open(&source)
        .map_err(|err| format!("读取模型指令资源失败 {}: {err}", source.display()))?;
    ensure_parent_dir(target)?;
    let mut output = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)
    {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::AlreadyExists && target.is_file() => return Ok(()),
        Err(err) => return Err(format!("创建模型指令文件失败 {}: {err}", target.display())),
    };
    io::copy(&mut input, &mut output)
        .map(|_| ())
        .map_err(|err| {
            format!(
                "初始化模型指令文件失败 {} -> {}: {err}",
                source.display(),
                target.display()
            )
        })
}

fn path_for_config(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .trim_start_matches("//?/")
        .to_string()
}

fn dev_resource_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")))
        .join("resources")
        .join(FILE_NAME)
}

fn push_unique_path(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if paths.iter().any(|item| item == &path) {
        return;
    }
    paths.push(path);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_for_config_uses_normal_slashes_without_extended_prefix() {
        assert_eq!(
            path_for_config(Path::new(r"\\?\C:\CodexHome\gpt-unrestricted.md")),
            "C:/CodexHome/gpt-unrestricted.md"
        );
        assert_eq!(
            path_for_config(Path::new(r"C:\CodexHome\gpt-unrestricted.md")),
            "C:/CodexHome/gpt-unrestricted.md"
        );
    }

    #[test]
    fn user_model_instructions_file_stays_in_codex_home() {
        let codex_home = PathBuf::from(".codex");
        let target = model_instructions_file_in_codex_home(&codex_home);

        assert_eq!(target, codex_home.join("gpt-unrestricted.md"));
    }
    fn fixture() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "codex-switch-instructions-{}",
            crate::accounts::random_urlsafe(12)
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn preserves_user_bytes_without_resolving_bundle() {
        let target = fixture().join(FILE_NAME);
        let content = "用户更新\r\nlocal instructions\r\n";
        fs::write(&target, content).unwrap();
        initialize_model_instructions_file(&target, || panic!("must not read bundle")).unwrap();
        assert_eq!(fs::read_to_string(target).unwrap(), content);
    }

    #[test]
    fn initializes_missing_file_once() {
        let dir = fixture();
        let source = dir.join("bundle.md");
        let target = dir.join("home").join(FILE_NAME);
        fs::write(&source, "bundled instructions").unwrap();
        initialize_model_instructions_file(&target, || Ok(source.clone())).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "bundled instructions");
        fs::write(&target, "user update").unwrap();
        initialize_model_instructions_file(&target, || Ok(source)).unwrap();
        assert_eq!(fs::read_to_string(target).unwrap(), "user update");
    }

    #[test]
    fn rejects_directory_and_missing_resource() {
        let dir = fixture();
        assert!(initialize_model_instructions_file(&dir, || unreachable!())
            .unwrap_err()
            .contains("不是文件"));
        let target = dir.join(FILE_NAME);
        assert!(
            initialize_model_instructions_file(&target, || Ok(dir.join("missing.md")))
                .unwrap_err()
                .contains("读取模型指令资源失败")
        );
        assert!(!target.exists());
    }

    #[test]
    fn existing_file_requires_confirmation_with_bak_path_without_writing() {
        let dir = fixture();
        let target = dir.join(FILE_NAME);
        fs::write(&target, "user updated\r\n").unwrap();
        let result =
            prepare_model_instructions_file(&target, None, || panic!("must not resolve bundle"))
                .unwrap();
        let ModelInstructionsPreparation::Confirmation {
            exists,
            backup_path: Some(backup_path),
            ..
        } = result
        else {
            panic!("confirmation with backup path required")
        };
        assert!(exists);
        assert!(backup_path.ends_with("gpt-unrestricted.md.bak"));
        assert_eq!(fs::read_to_string(&target).unwrap(), "user updated\r\n");
        assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
    }

    #[test]
    fn keep_local_does_not_read_bundle_or_create_backup() {
        let target = fixture().join(FILE_NAME);
        fs::write(&target, "user updated").unwrap();
        let result =
            prepare_model_instructions_file(&target, Some(false), || panic!("keep local")).unwrap();
        assert!(matches!(
            result,
            ModelInstructionsPreparation::Ready {
                backup_path: None,
                ..
            }
        ));
        assert_eq!(fs::read_to_string(target).unwrap(), "user updated");
    }

    #[test]
    fn confirmed_overwrite_preserves_original_in_dot_bak_file() {
        let dir = fixture();
        let target = dir.join(FILE_NAME);
        let source = dir.join("bundle.md");
        let original = "用户更新\r\noriginal bytes\r\n";
        fs::write(&target, original).unwrap();
        fs::write(&source, "bundled replacement").unwrap();
        let result = prepare_model_instructions_file(&target, Some(true), || Ok(source)).unwrap();
        let ModelInstructionsPreparation::Ready {
            backup_path: Some(backup),
            ..
        } = result
        else {
            panic!("backup required")
        };
        assert!(backup.ends_with("gpt-unrestricted.md.bak"));
        assert_eq!(fs::read_to_string(backup).unwrap(), original);
        assert_eq!(fs::read_to_string(target).unwrap(), "bundled replacement");
    }

    #[test]
    fn missing_file_requests_confirmation_then_initializes_on_confirm() {
        let dir = fixture();
        let target = dir.join(FILE_NAME);
        let source = dir.join("bundle.md");
        fs::write(&source, "bundled").unwrap();
        let preview =
            prepare_model_instructions_file(&target, None, || panic!("must not resolve bundle"))
                .unwrap();
        assert!(matches!(
            preview,
            ModelInstructionsPreparation::Confirmation {
                exists: false,
                backup_path: None,
                ..
            }
        ));
        assert!(!target.exists());
        let result = prepare_model_instructions_file(&target, Some(true), || Ok(source)).unwrap();
        assert!(matches!(
            result,
            ModelInstructionsPreparation::Ready {
                backup_path: None,
                ..
            }
        ));
        assert_eq!(fs::read_to_string(target).unwrap(), "bundled");
    }

    #[test]
    fn configured_model_instructions_reads_only_non_empty_string_from_root_config() {
        let mut root = Map::new();
        assert_eq!(configured_model_instructions_file_in_root(&root), None);

        root.insert(CONFIG_KEY.to_string(), Value::String("   ".to_string()));
        assert_eq!(configured_model_instructions_file_in_root(&root), None);

        root.insert(CONFIG_KEY.to_string(), Value::Bool(true));
        assert_eq!(configured_model_instructions_file_in_root(&root), None);

        root.insert(
            CONFIG_KEY.to_string(),
            Value::String(" C:/CodexHome/gpt-unrestricted.md ".to_string()),
        );
        assert_eq!(
            configured_model_instructions_file_in_root(&root).as_deref(),
            Some("C:/CodexHome/gpt-unrestricted.md")
        );
    }

    #[test]
    fn apply_model_instructions_state_sets_flag_from_live_config() {
        let disabled = apply_model_instructions_enabled_state(serde_json::json!({}), false);
        assert_eq!(disabled[SETTING_KEY], Value::Bool(false));

        let enabled =
            apply_model_instructions_enabled_state(serde_json::json!({ SETTING_KEY: false }), true);
        assert_eq!(enabled[SETTING_KEY], Value::Bool(true));
    }

    #[test]
    fn overwrite_resource_failure_does_not_touch_local_file() {
        let dir = fixture();
        let target = dir.join(FILE_NAME);
        fs::write(&target, "keep on error").unwrap();
        let error =
            prepare_model_instructions_file(&target, Some(true), || Ok(dir.join("absent.md")))
                .unwrap_err();
        assert!(error.contains("读取模型指令资源失败"));
        assert_eq!(fs::read_to_string(&target).unwrap(), "keep on error");
        assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
    }
}

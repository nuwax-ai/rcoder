//! Identity-bound recovery of locked skills. No receipt grants deletion rights
//! over an unverified directory, and incomplete copies are never discarded.

use std::path::{Path, PathBuf};

use tokio::fs;

use crate::error::{AppError, AppResult};

use super::DYNAMIC_ADD_LOCK;
use lock::{DirectoryIdentity, checked_directory, identity};
use receipt::{Phase, Receipt, Skill, SkillPhase, SourceLayout, StoredReceipt};

// 锁原语已上提为 service 级共享模块（技能 fan-out 与保留重建共用同一把工作区锁）；
// 以模块别名承接本子树既有的 `lock::` 引用，行为与可见性不变。
use crate::service::workspace_lock as lock;
mod receipt;
mod receipt_io;

pub(super) use lock::{WorkspaceGuard, acquire};

#[cfg(test)]
use receipt::LegacyReceipt as PreserveReceipt;

#[cfg(test)]
const PRESERVE_RECEIPT_VERSION: u32 = 1;

#[cfg(test)]
fn publish_preserve_receipt<F>(path: &Path, write: F) -> AppResult<()>
where
    F: FnOnce(&mut std::fs::File) -> std::io::Result<()>,
{
    receipt::publish(path, write)
}

#[cfg(test)]
async fn persist_receipt(workspace: &Path, value: &PreserveReceipt) -> AppResult<()> {
    receipt::validate_names(value.skills.iter().map(String::as_str))?;
    receipt::write_json(workspace, &preserve_receipt_path(workspace), value)
}

#[cfg(test)]
fn preserved_skill_path(workspace: &Path, name: &str) -> PathBuf {
    match receipt::read(workspace, &preserve_receipt_path(workspace)).expect("read test receipt") {
        Some(StoredReceipt::Current(value)) => {
            let skill = value
                .skills
                .iter()
                .find(|skill| skill.name == name)
                .expect("test skill");
            source_path(workspace, &value, skill)
        }
        Some(StoredReceipt::Legacy(_, _)) => preserve_area(workspace).join(name),
        None => panic!("test preserve receipt missing"),
    }
}

fn preserve_area(workspace: &Path) -> PathBuf {
    workspace.join(".agents/.preserved-skills")
}

fn preserve_receipt_path(workspace: &Path) -> PathBuf {
    preserve_area(workspace).join("receipt.json")
}

fn source_path(workspace: &Path, receipt: &Receipt, skill: &Skill) -> PathBuf {
    match skill.source_layout {
        SourceLayout::Operation => preserve_area(workspace)
            .join(&receipt.data_dir)
            .join(&skill.name),
        SourceLayout::Legacy => preserve_area(workspace).join(&skill.name),
    }
}

fn target_path(workspace: &Path, skill: &Skill) -> PathBuf {
    workspace.join(".agents/skills").join(&skill.name)
}

fn optional_identity(path: &Path) -> AppResult<Option<DirectoryIdentity>> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => identity(path, true).map(Some),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(AppError::system(format!(
            "inspect {}: {error}",
            path.display()
        ))),
    }
}

async fn move_exact_directory(
    workspace: &Path,
    source: &Path,
    target: &Path,
    expected: &DirectoryIdentity,
) -> AppResult<()> {
    let root = workspace.to_path_buf();
    let source = source.to_path_buf();
    let target = target.to_path_buf();
    let expected = expected.clone();
    tokio::task::spawn_blocking(move || {
        #[cfg(unix)]
        {
            use crate::path_safety::ScopedParent;
            let source_relative = source.strip_prefix(&root).map_err(|error| {
                AppError::system(format!("preserved skill source scope: {error}"))
            })?;
            let target_relative = target.strip_prefix(&root).map_err(|error| {
                AppError::system(format!("preserved skill target scope: {error}"))
            })?;
            let from = ScopedParent::capture(&root, source_relative, false)?
                .ok_or_else(|| AppError::system("preserved skill source parent disappeared"))?;
            let to = ScopedParent::capture(&root, target_relative, false)?
                .ok_or_else(|| AppError::system("preserved skill target parent disappeared"))?;
            #[cfg(test)]
            test_gate::after_rename_capture(&root)?;
            let opened = from.open_directory()?;
            if lock::file_identity(&opened)? != expected || to.leaf_exists()? {
                return Err(AppError::system(
                    "preserved skill or its target changed before rename",
                ));
            }
            // Both directions of this move touch live `.agents` paths (skills or
            // the operation area a later restore reads from), so keep strict
            // atomic no-replace semantics: no checked plain-rename fallback.
            #[cfg(all(test, any(target_os = "linux", target_os = "macos", target_os = "ios")))]
            if test_gate::strict_rename_refused(&root) {
                return Err(AppError::system(format!(
                    "move locked skill {} to {}: Invalid argument (os error 22); recovery evidence retained",
                    source.display(),
                    target.display()
                )));
            }
            from.rename_to_noreplace(&to).map_err(|error| {
                AppError::system(format!(
                    "move locked skill {} to {}: {error}; recovery evidence retained",
                    source.display(),
                    target.display()
                ))
            })?;
            from.sync_parent()?;
            to.sync_parent()?;
            if lock::file_identity(&to.open_directory()?)? != expected {
                return Err(AppError::system(
                    "moved skill identity is unconfirmed; receipt retained",
                ));
            }
            // Never claim that the caller's pathname still identifies this
            // result when an ancestor has changed during the captured move.
            let current_from = ScopedParent::capture(&root, source_relative, false)?
                .ok_or_else(|| AppError::system("skill source binding changed after rename"))?;
            let current_to = ScopedParent::capture(&root, target_relative, false)?
                .ok_or_else(|| AppError::system("skill target binding changed after rename"))?;
            if !from.same_parent(&current_from)?
                || !to.same_parent(&current_to)?
                || lock::file_identity(&current_to.open_directory()?)? != expected
            {
                return Err(AppError::system(
                    "skill pathname binding changed; moved data and receipt retained",
                ));
            }
        }
        #[cfg(not(unix))]
        {
            checked_directory(
                &root,
                source
                    .parent()
                    .ok_or_else(|| AppError::system("preserved skill has no source parent"))?,
            )?;
            checked_directory(
                &root,
                target
                    .parent()
                    .ok_or_else(|| AppError::system("preserved skill has no target parent"))?,
            )?;
            if optional_identity(&source)?.as_ref() != Some(&expected)
                || optional_identity(&target)?.is_some()
            {
                return Err(AppError::system(
                    "preserved skill or its target changed before rename",
                ));
            }
            std::fs::rename(&source, &target).map_err(|error| {
                AppError::system(format!(
                    "move locked skill {} to {}: {error}; recovery evidence retained",
                    source.display(),
                    target.display()
                ))
            })?;
            if identity(&target, true)? != expected {
                return Err(AppError::system(
                    "moved skill identity is unconfirmed; receipt retained",
                ));
            }
        }
        Ok(())
    })
    .await
    .map_err(|error| AppError::system(format!("skill rename worker interrupted: {error}")))?
}

fn validate_binding(workspace: &Path, value: &Receipt) -> AppResult<()> {
    receipt::validate_names(value.skills.iter().map(|skill| skill.name.as_str()))?;
    receipt::validate_name(&value.data_dir)?;
    let canonical = std::fs::canonicalize(workspace)?;
    if value.workspace_root != canonical.to_string_lossy()
        || value.workspace_identity != identity(&canonical, true)?
    {
        return Err(AppError::system(
            "preserve receipt belongs to a different workspace identity; receipt and copies retained",
        ));
    }
    let area = preserve_area(workspace);
    checked_directory(&canonical, &area)?;
    let data = area.join(&value.data_dir);
    if identity(&data, true)? != value.data_identity {
        return Err(AppError::system(
            "preserve data directory identity changed; receipt and copies retained",
        ));
    }
    Ok(())
}

fn save_owned(workspace: &Path, value: &mut Receipt) -> AppResult<()> {
    validate_binding(workspace, value)?;
    let path = preserve_receipt_path(workspace);
    let captured = receipt::Captured::capture(workspace, &path)?
        .ok_or_else(|| AppError::system("preserve receipt parent disappeared"))?;
    let Some(StoredReceipt::Current(current)) = captured.read()? else {
        return Err(AppError::system(
            "preserve operation receipt disappeared or changed version",
        ));
    };
    if current.operation_id != value.operation_id
        || current.data_dir != value.data_dir
        || current.data_identity != value.data_identity
        || current.revision != value.revision
    {
        return Err(AppError::system(
            "preserve operation identity or revision changed; refusing late publication",
        ));
    }
    value.revision = value
        .revision
        .checked_add(1)
        .ok_or_else(|| AppError::system("preserve receipt revision overflow"))?;
    captured.write_json(value)
}

fn new_receipt(workspace: &Path, operation_id: String, skills: Vec<Skill>) -> AppResult<Receipt> {
    let canonical = std::fs::canonicalize(workspace)?;
    let area = preserve_area(&canonical);
    std::fs::create_dir_all(&area)?;
    checked_directory(&canonical, &area)?;
    let data_dir = format!(".operation-{}", uuid::Uuid::now_v7().simple());
    let data = area.join(&data_dir);
    std::fs::create_dir(&data)?;
    Ok(Receipt {
        version: receipt::VERSION,
        operation_id,
        workspace_root: canonical.to_string_lossy().into_owned(),
        workspace_identity: identity(&canonical, true)?,
        data_dir,
        data_identity: identity(&data, true)?,
        revision: 0,
        phase: Phase::Preserving,
        skills,
    })
}

fn migrate_legacy(
    workspace: &Path,
    legacy: receipt::LegacyReceipt,
    original: &[u8],
) -> AppResult<Receipt> {
    use sha2::Digest as _;
    receipt::validate_names(legacy.skills.iter().map(String::as_str))?;
    let canonical = std::fs::canonicalize(workspace)?;
    if legacy.workspace_root != canonical.to_string_lossy() {
        return Err(AppError::system(
            "legacy preserve receipt belongs to another workspace",
        ));
    }
    checked_directory(&canonical, &preserve_area(workspace))?;
    let mut skills = Vec::with_capacity(legacy.skills.len());
    for name in &legacy.skills {
        let source = preserve_area(workspace).join(name);
        let target = workspace.join(".agents/skills").join(name);
        let captured = match (optional_identity(&source)?, optional_identity(&target)?) {
            (Some(id), None) | (None, Some(id)) => id,
            (Some(_), Some(_)) => {
                return Err(AppError::system(format!(
                    "legacy locked skill {name:?} has two unproven copies at {} and {}; both copies and original receipt retained",
                    source.display(),
                    target.display()
                )));
            }
            (None, None) => {
                return Err(AppError::system(format!(
                    "legacy locked skill {name:?} is unavailable at {} and {}; original receipt retained",
                    source.display(),
                    target.display()
                )));
            }
        };
        skills.push(Skill {
            name: name.clone(),
            identity: captured,
            phase: SkillPhase::Planned,
            source_layout: SourceLayout::Legacy,
        });
    }
    let history = workspace.join(".agents/.skill-preservation-history");
    std::fs::create_dir_all(&history)?;
    checked_directory(&canonical, &history)?;
    let backup = history.join(format!(
        "legacy-{}.json",
        hex::encode(sha2::Sha256::digest(original))
    ));
    match receipt::read_bytes(workspace, &backup)? {
        Some(existing) if existing == original => {}
        Some(_) => {
            return Err(AppError::system(
                "legacy preserve receipt backup conflicts; originals retained",
            ));
        }
        None => receipt::write_bytes(workspace, &backup, original)?,
    }
    if receipt::read_bytes(workspace, &preserve_receipt_path(workspace))?.as_deref()
        != Some(original)
    {
        return Err(AppError::system(
            "legacy preserve receipt changed before migration",
        ));
    }
    let value = new_receipt(workspace, legacy.operation_id, skills)?;
    receipt::write_json(workspace, &preserve_receipt_path(workspace), &value)?;
    Ok(value)
}

async fn restore_entries(workspace: &Path, value: &mut Receipt) -> AppResult<()> {
    validate_binding(workspace, value)?;
    // Inspect the entire set before advancing the durable phase or moving an
    // earlier valid item. A malformed or conflicting later item is not success.
    for skill in &value.skills {
        let source = source_path(workspace, value, skill);
        let target = target_path(workspace, skill);
        match (optional_identity(&source)?, optional_identity(&target)?) {
            (Some(id), None) | (None, Some(id)) if id == skill.identity => {}
            _ => {
                return Err(AppError::system(format!(
                    "locked skill {:?} is unavailable, conflicting, or changed identity at {} and {}; copies and receipt retained",
                    skill.name,
                    source.display(),
                    target.display()
                )));
            }
        }
    }
    fs::create_dir_all(workspace.join(".agents/skills")).await?;
    checked_directory(workspace, &workspace.join(".agents/skills"))?;
    value.phase = Phase::Restoring;
    save_owned(workspace, value)?;
    for index in 0..value.skills.len() {
        validate_binding(workspace, value)?;
        let skill = &value.skills[index];
        let source = source_path(workspace, value, skill);
        let target = target_path(workspace, skill);
        match (optional_identity(&source)?, optional_identity(&target)?) {
            (Some(source_id), None) if source_id == skill.identity => {
                value.skills[index].phase = SkillPhase::RestoreAccepted;
                save_owned(workspace, value)?;
                let expected = value.skills[index].identity.clone();
                move_exact_directory(workspace, &source, &target, &expected).await?;
                if identity(&target, true)? != value.skills[index].identity {
                    return Err(AppError::system(format!(
                        "restored locked skill {:?} changed identity; receipt retained",
                        value.skills[index].name
                    )));
                }
            }
            (None, Some(target_id)) if target_id == skill.identity => {}
            (Some(_), Some(_)) => {
                return Err(AppError::system(format!(
                    "locked skill {:?} conflicts at {} and {}; target ownership unconfirmed; both copies and receipt retained",
                    skill.name,
                    source.display(),
                    target.display()
                )));
            }
            _ => {
                return Err(AppError::system(format!(
                    "locked skill {:?} is missing or changed identity at {} and {}; recovery evidence retained",
                    skill.name,
                    source.display(),
                    target.display()
                )));
            }
        }
        value.skills[index].phase = SkillPhase::Restored;
        save_owned(workspace, value)?;
    }
    value.phase = Phase::Restored;
    save_owned(workspace, value)?;
    confirm_finished(workspace, value).await
}

async fn confirm_finished(workspace: &Path, value: &Receipt) -> AppResult<()> {
    validate_binding(workspace, value)?;
    let captured_receipt =
        receipt::Captured::capture(workspace, &preserve_receipt_path(workspace))?.ok_or_else(
            || AppError::system("preserve receipt parent disappeared before confirmation"),
        )?;
    let Some(StoredReceipt::Current(current)) = captured_receipt.read()? else {
        return Err(AppError::system(
            "preserve receipt changed before confirmation",
        ));
    };
    if current.operation_id != value.operation_id
        || current.data_identity != value.data_identity
        || current.data_dir != value.data_dir
        || current.revision != value.revision
        || current.phase != Phase::Restored
    {
        return Err(AppError::system(
            "preserve confirmation belongs to a different operation",
        ));
    }
    for skill in &value.skills {
        if optional_identity(&source_path(workspace, value, skill))?.is_some()
            || optional_identity(&target_path(workspace, skill))?.as_ref() != Some(&skill.identity)
            || skill.phase != SkillPhase::Restored
        {
            return Err(AppError::system(
                "locked skill completion is unconfirmed; receipt retained",
            ));
        }
    }
    // Only empty owned directories can be cleaned. Unknown files are retained.
    let data = preserve_area(workspace).join(&value.data_dir);
    #[cfg(unix)]
    {
        use crate::path_safety::ScopedParent;
        use rustix::fs::{Mode, OFlags};
        let relative = data
            .strip_prefix(workspace)
            .map_err(|error| AppError::system(format!("preserve data scope: {error}")))?;
        let data_parent = ScopedParent::capture(workspace, relative, false)?
            .ok_or_else(|| AppError::system("preserve data parent disappeared before cleanup"))?;
        let opened = data_parent.open_directory()?;
        if lock::file_identity(&opened)? != value.data_identity {
            return Err(AppError::system(
                "preserve data identity changed before cleanup",
            ));
        }
        let readable = rustix::fs::openat(
            &opened,
            ".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(std::io::Error::from)?;
        let mut entries = rustix::fs::Dir::read_from(&readable).map_err(std::io::Error::from)?;
        for entry in &mut entries {
            let entry = entry.map_err(std::io::Error::from)?;
            if !matches!(entry.file_name().to_bytes(), b"." | b"..") {
                return Err(AppError::system(
                    "preserve data contains unconfirmed entries; receipt retained",
                ));
            }
        }
        captured_receipt.check_binding()?;
        captured_receipt.remove()?;
        if lock::file_identity(&data_parent.open_directory()?)? != value.data_identity {
            return Err(AppError::system(
                "confirmed preserve data identity changed; directory retained",
            ));
        }
        if let Err(error) = data_parent.remove_directory() {
            tracing::warn!(%error, data = %data.display(), "empty confirmed preserve directory retained");
        }
        let area_relative = preserve_area(workspace)
            .strip_prefix(workspace)
            .map_err(|error| AppError::system(format!("preserve area scope: {error}")))?
            .to_owned();
        if let Some(area_parent) = ScopedParent::capture(workspace, &area_relative, false)?
            && let Err(error) = area_parent.remove_directory()
        {
            tracing::warn!(%error, "confirmed preserve area has retained entries");
        }
    }
    #[cfg(not(unix))]
    {
        if std::fs::read_dir(&data)?.next().is_some() {
            return Err(AppError::system(
                "preserve data contains unconfirmed entries; receipt retained",
            ));
        }
        captured_receipt.check_binding()?;
        captured_receipt.remove()?;
        if identity(&data, true)? != value.data_identity {
            return Err(AppError::system(
                "confirmed preserve data identity changed; directory retained",
            ));
        }
        if let Err(error) = fs::remove_dir(&data).await {
            tracing::warn!(%error, data = %data.display(), "empty confirmed preserve directory retained");
        }
        if let Err(error) = fs::remove_dir(preserve_area(workspace)).await {
            tracing::warn!(%error, "confirmed preserve area has retained entries");
        }
    }
    Ok(())
}

pub(super) async fn resume_unfinished_preservation(workspace: &Path) -> AppResult<()> {
    let stored = receipt::read(workspace, &preserve_receipt_path(workspace))?;
    let mut value = match stored {
        None => return Ok(()),
        Some(StoredReceipt::Current(value)) => value,
        Some(StoredReceipt::Legacy(legacy, bytes)) => migrate_legacy(workspace, legacy, &bytes)?,
    };
    restore_entries(workspace, &mut value).await
}

pub(super) struct PreserveAreaHandle {
    operation_id: String,
}

/// Outcome of scanning and preparing locked skills before a workspace rebuild.
pub(super) enum PreservedSkills {
    /// Locked skills were moved into the operation-owned preserve area (or there
    /// were none); the rebuild deletes and recreates `.agents/{skills,agents}`
    /// and restores them from the receipt.
    Moved { handle: Option<PreserveAreaHandle> },
    /// The filesystem refuses `renameat2(RENAME_NOREPLACE)` for directory
    /// moves. Locked skills stay in place; the rebuild only clears the other
    /// entries through the same bound `.agents/skills` directory object.
    InPlace {
        /// Bound `.agents/skills` handle, captured without following links.
        #[cfg(unix)]
        dir: std::fs::File,
        dir_identity: DirectoryIdentity,
        skills: Vec<(String, DirectoryIdentity)>,
    },
}

impl PreservedSkills {
    pub(super) fn in_place(&self) -> bool {
        matches!(self, Self::InPlace { .. })
    }
}

/// A locked skill found under `.agents/skills`.
struct ScannedSkill {
    name: String,
    identity: DirectoryIdentity,
}

/// Capture `.agents/skills` as a directory handle bound to `workspace`.
/// Ancestor links resolve within the workspace; the final component is opened
/// without following links. Scanning, probing and clearing all use this handle.
#[cfg(unix)]
fn capture_skills_dir(workspace: &Path) -> AppResult<(std::fs::File, DirectoryIdentity)> {
    use crate::path_safety::ScopedParent;
    let parent = ScopedParent::capture(workspace, Path::new(".agents/skills"), false)?
        .ok_or_else(|| AppError::system("skills directory parent disappeared"))?;
    let dir = parent
        .open_directory()
        .map_err(|error| AppError::system(format!("open skills directory: {error}")))?;
    let dir_identity = lock::file_identity(&dir)?;
    Ok((dir, dir_identity))
}

/// List `.agents/skills` entries through the bound directory handle and collect
/// directories carrying `.dynamic_add.lock`.
#[cfg(unix)]
fn scan_locked_skills_at(dir: &std::fs::File) -> AppResult<Vec<ScannedSkill>> {
    use rustix::fs::{self, AtFlags, FileType, Mode, OFlags};
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let readable = fs::openat(
        dir,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| AppError::system(format!("read skills directory: {error}")))?;
    let mut skills = Vec::new();
    for entry in fs::Dir::read_from(&readable)
        .map_err(|error| AppError::system(format!("list skills directory: {error}")))?
    {
        let entry =
            entry.map_err(|error| AppError::system(format!("list skills entry: {error}")))?;
        let bytes = entry.file_name().to_bytes();
        if matches!(bytes, b"." | b"..") {
            continue;
        }
        let os_name = OsStr::from_bytes(bytes);
        let stat = fs::statat(dir, os_name, AtFlags::SYMLINK_NOFOLLOW).map_err(|error| {
            AppError::system(format!(
                "inspect skill entry {}: {error}",
                os_name.to_string_lossy()
            ))
        })?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
            continue;
        }
        let lock = Path::new(os_name).join(DYNAMIC_ADD_LOCK);
        match fs::statat(dir, &lock, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => {}
            Err(rustix::io::Errno::NOENT) => continue,
            Err(error) => {
                return Err(AppError::system(format!(
                    "inspect lock marker of skill {}: {error}",
                    os_name.to_string_lossy()
                )));
            }
        }
        let name = os_name
            .to_str()
            .ok_or_else(|| {
                AppError::system("locked skill name cannot be represented in its preserve receipt")
            })?
            .to_string();
        receipt::validate_name(&name)?;
        let child = std::fs::File::from(
            fs::openat(
                dir,
                os_name,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|error| AppError::system(format!("open locked skill {name}: {error}")))?,
        );
        skills.push(ScannedSkill {
            name,
            identity: lock::file_identity(&child)?,
        });
    }
    Ok(skills)
}

/// Path-based scan used on non-Unix platforms (no fd-relative capability).
#[cfg(not(unix))]
async fn scan_locked_skills_path(skills_dir: &Path) -> AppResult<Vec<ScannedSkill>> {
    let mut skills = Vec::new();
    let mut entries = fs::read_dir(skills_dir).await?;
    while let Some(entry) = entries.next_entry().await? {
        if entry.file_type().await?.is_dir()
            && fs::try_exists(entry.path().join(DYNAMIC_ADD_LOCK)).await?
        {
            let name = entry.file_name().into_string().map_err(|_| {
                AppError::system("locked skill name cannot be represented in its preserve receipt")
            })?;
            receipt::validate_name(&name)?;
            skills.push(ScannedSkill {
                name,
                identity: identity(&entry.path(), true)?,
            });
        }
    }
    Ok(skills)
}

/// Probe whether the bound `.agents/skills` directory accepts atomic
/// `RENAME_NOREPLACE` for directory moves. When it does not, locked skills
/// must not be moved through live paths at all; the caller keeps them in place.
#[cfg(unix)]
async fn directory_noreplace_supported(dir: &std::fs::File, workspace: &Path) -> AppResult<bool> {
    #[cfg(all(test, any(target_os = "linux", target_os = "macos", target_os = "ios")))]
    if test_gate::noreplace_unsupported(workspace) {
        return Ok(false);
    }
    #[cfg(not(all(test, any(target_os = "linux", target_os = "macos", target_os = "ios"))))]
    let _ = workspace;
    let handle = dir
        .try_clone()
        .map_err(|error| AppError::system(format!("clone skills directory handle: {error}")))?;
    tokio::task::spawn_blocking(move || rename_noreplace::directory_noreplace_supported(&handle))
        .await
        .map_err(|error| AppError::system(format!("rename probe worker interrupted: {error}")))?
        .map_err(|error| AppError::system(format!("probe renameat2(RENAME_NOREPLACE): {error}")))
}

/// Verify the bound `.agents/skills` directory and every locked skill through
/// the same directory handle, before anything is cleared or rebuilt.
#[cfg(unix)]
fn verify_inplace_skills(
    dir: &std::fs::File,
    dir_identity: &DirectoryIdentity,
    skills: &[(String, DirectoryIdentity)],
) -> AppResult<()> {
    use rustix::fs::{self, AtFlags, Mode, OFlags};
    if lock::file_identity(dir)? != *dir_identity {
        return Err(AppError::system(
            "skills directory binding changed before in-place rebuild; workspace not cleared",
        ));
    }
    for (name, expected) in skills {
        let child = fs::openat(
            dir,
            name.as_str(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| {
            AppError::system(format!(
                "locked skill {name:?} changed before in-place rebuild: {error}; workspace not cleared"
            ))
        })?;
        if lock::file_identity(&std::fs::File::from(child))? != *expected {
            return Err(AppError::system(format!(
                "locked skill {name:?} changed before in-place rebuild; workspace not cleared"
            )));
        }
        let lock = Path::new(name.as_str()).join(DYNAMIC_ADD_LOCK);
        if let Err(error) = fs::statat(dir, &lock, AtFlags::SYMLINK_NOFOLLOW) {
            return Err(AppError::system(format!(
                "locked skill {name:?} lost its lock marker before in-place rebuild: {error}; workspace not cleared"
            )));
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn verify_inplace_skills(
    skills_dir: &Path,
    dir_identity: &DirectoryIdentity,
    skills: &[(String, DirectoryIdentity)],
) -> AppResult<()> {
    if identity(skills_dir, true)? != *dir_identity {
        return Err(AppError::system(
            "skills directory binding changed before in-place rebuild; workspace not cleared",
        ));
    }
    for (name, expected) in skills {
        let path = skills_dir.join(name);
        if optional_identity(&path)?.as_ref() != Some(expected)
            || std::fs::symlink_metadata(path.join(DYNAMIC_ADD_LOCK)).is_err()
        {
            return Err(AppError::system(format!(
                "locked skill {name:?} changed before in-place rebuild; workspace not cleared"
            )));
        }
    }
    Ok(())
}

pub(super) async fn preserve_locked_skills(
    skills_dir: &Path,
    workspace: &Path,
) -> AppResult<PreservedSkills> {
    #[cfg(unix)]
    let _ = skills_dir;
    #[cfg(unix)]
    let (dir, dir_identity, mut scanned) = {
        let ws = workspace.to_path_buf();
        tokio::task::spawn_blocking(move || -> AppResult<_> {
            let (dir, dir_identity) = capture_skills_dir(&ws)?;
            let scanned = scan_locked_skills_at(&dir)?;
            Ok((dir, dir_identity, scanned))
        })
        .await
        .map_err(|error| AppError::system(format!("skills scan worker interrupted: {error}")))??
    };
    #[cfg(not(unix))]
    let dir_identity = identity(skills_dir, true)?;
    #[cfg(not(unix))]
    let mut scanned = scan_locked_skills_path(skills_dir).await?;

    if scanned.is_empty() {
        return Ok(PreservedSkills::Moved { handle: None });
    }
    scanned.sort_by(|left, right| left.name.cmp(&right.name));
    if receipt::read(workspace, &preserve_receipt_path(workspace))?.is_some() {
        return Err(AppError::system(
            "previous skill preservation is unfinished; retry its recovery",
        ));
    }
    #[cfg(unix)]
    let supported = directory_noreplace_supported(&dir, workspace).await?;
    #[cfg(not(unix))]
    let supported = false;
    if !supported {
        return Ok(PreservedSkills::InPlace {
            #[cfg(unix)]
            dir,
            dir_identity,
            skills: scanned
                .into_iter()
                .map(|skill| (skill.name, skill.identity))
                .collect(),
        });
    }
    let skills: Vec<Skill> = scanned
        .into_iter()
        .map(|skill| Skill {
            name: skill.name,
            identity: skill.identity,
            phase: SkillPhase::Planned,
            source_layout: SourceLayout::Operation,
        })
        .collect();
    let mut value = new_receipt(workspace, uuid::Uuid::now_v7().simple().to_string(), skills)?;
    receipt::write_json(workspace, &preserve_receipt_path(workspace), &value)?;
    for index in 0..value.skills.len() {
        validate_binding(workspace, &value)?;
        let target = source_path(workspace, &value, &value.skills[index]);
        let source = target_path(workspace, &value.skills[index]);
        if optional_identity(&source)?.as_ref() != Some(&value.skills[index].identity)
            || optional_identity(&target)?.is_some()
        {
            return Err(AppError::system(
                "locked skill source identity changed before preservation",
            ));
        }
        let expected = value.skills[index].identity.clone();
        move_exact_directory(workspace, &source, &target, &expected).await?;
        if identity(&target, true)? != value.skills[index].identity {
            return Err(AppError::system(
                "preserved skill identity changed; both locations retained for inspection",
            ));
        }
        value.skills[index].phase = SkillPhase::Preserved;
        save_owned(workspace, &mut value)?;
    }
    value.phase = Phase::Preserved;
    save_owned(workspace, &mut value)?;
    Ok(PreservedSkills::Moved {
        handle: Some(PreserveAreaHandle {
            operation_id: value.operation_id,
        }),
    })
}

/// Remove every entry under the bound `.agents/skills` directory except the
/// verified locked skill directories. Used when the filesystem refuses
/// `RENAME_NOREPLACE`: locked skills stay in place and never move through a
/// live path. The directory binding and locked skills are verified through the
/// same handle before anything is removed; a changed binding stops cleanup.
pub(super) async fn clear_skills_except_locked(
    preserved: &PreservedSkills,
    workspace: &Path,
) -> AppResult<()> {
    let PreservedSkills::InPlace {
        #[cfg(unix)]
        dir,
        dir_identity,
        skills,
    } = preserved
    else {
        return Ok(());
    };
    #[cfg(unix)]
    {
        let _ = workspace;
        let dir = dir
            .try_clone()
            .map_err(|error| AppError::system(format!("clone skills directory handle: {error}")))?;
        let dir_identity = dir_identity.clone();
        let skills = skills.clone();
        tokio::task::spawn_blocking(move || -> AppResult<()> {
            verify_inplace_skills(&dir, &dir_identity, &skills)?;
            clear_skills_at(&dir, &skills)
        })
        .await
        .map_err(|error| AppError::system(format!("skills cleanup worker interrupted: {error}")))?
    }
    #[cfg(not(unix))]
    {
        let skills_dir = workspace.join(".agents/skills");
        verify_inplace_skills(&skills_dir, dir_identity, skills)?;
        let locked: std::collections::HashSet<&str> =
            skills.iter().map(|(name, _)| name.as_str()).collect();
        let mut entries = fs::read_dir(&skills_dir).await?;
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name().to_string_lossy().into_owned();
            if locked.contains(name.as_str()) {
                continue;
            }
            let path = entry.path();
            if entry.file_type().await?.is_dir() {
                fs::remove_dir_all(&path).await?;
            } else {
                fs::remove_file(&path).await?;
            }
        }
        Ok(())
    }
}

/// Enumerate the bound skills directory and remove every entry that is not a
/// verified locked skill. All operations are relative to `dir`; symlinks are
/// unlinked, never followed.
#[cfg(unix)]
fn clear_skills_at(dir: &std::fs::File, skills: &[(String, DirectoryIdentity)]) -> AppResult<()> {
    use rustix::fs::{self, Mode, OFlags};
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let readable = fs::openat(
        dir,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| AppError::system(format!("read skills directory: {error}")))?;
    let mut names = Vec::new();
    for entry in fs::Dir::read_from(&readable)
        .map_err(|error| AppError::system(format!("list skills directory: {error}")))?
    {
        let entry =
            entry.map_err(|error| AppError::system(format!("list skills entry: {error}")))?;
        let bytes = entry.file_name().to_bytes();
        if !matches!(bytes, b"." | b"..") {
            names.push(OsStr::from_bytes(bytes).to_os_string());
        }
    }
    for name in names {
        let os_name = name.as_os_str();
        if skills
            .iter()
            .any(|(locked, _)| os_name == OsStr::new(locked))
        {
            continue;
        }
        remove_tree_at(dir, os_name).map_err(|error| {
            AppError::system(format!("clear {}: {error}", os_name.to_string_lossy()))
        })?;
    }
    Ok(())
}

/// Remove a directory entry through the captured parent handle. Symlinks are
/// unlinked, never followed; directories are emptied recursively without
/// leaving the captured parent.
#[cfg(unix)]
fn remove_tree_at(dir: &std::fs::File, name: &std::ffi::OsStr) -> std::io::Result<()> {
    use rustix::fs::{self, AtFlags, FileType, Mode, OFlags};
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let stat = fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        return fs::unlinkat(dir, name, AtFlags::empty()).map_err(Into::into);
    }
    let child = std::fs::File::from(fs::openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let readable = fs::openat(
        &child,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    for entry in fs::Dir::read_from(&readable)? {
        let entry = entry?;
        let bytes = entry.file_name().to_bytes();
        if matches!(bytes, b"." | b"..") {
            continue;
        }
        remove_tree_at(&child, OsStr::from_bytes(bytes))?;
    }
    fs::unlinkat(dir, name, AtFlags::REMOVEDIR).map_err(Into::into)
}

pub(super) fn before_rebuild(preserved: &PreservedSkills, workspace: &Path) -> AppResult<()> {
    match preserved {
        PreservedSkills::Moved { handle } => before_rebuild_moved(handle, workspace),
        PreservedSkills::InPlace {
            #[cfg(unix)]
            dir,
            dir_identity,
            skills,
        } => {
            #[cfg(unix)]
            {
                let _ = workspace;
                verify_inplace_skills(dir, dir_identity, skills)
            }
            #[cfg(not(unix))]
            {
                let skills_dir = workspace.join(".agents/skills");
                verify_inplace_skills(&skills_dir, dir_identity, skills)
            }
        }
    }
}

fn before_rebuild_moved(handle: &Option<PreserveAreaHandle>, workspace: &Path) -> AppResult<()> {
    let Some(handle) = handle else {
        return Ok(());
    };
    let Some(StoredReceipt::Current(mut value)) =
        receipt::read(workspace, &preserve_receipt_path(workspace))?
    else {
        return Err(AppError::system(
            "preserve receipt disappeared before workspace rebuild",
        ));
    };
    if value.operation_id != handle.operation_id || value.phase != Phase::Preserved {
        return Err(AppError::system(
            "workspace rebuild belongs to a different preservation",
        ));
    }
    validate_binding(workspace, &value)?;
    for skill in &value.skills {
        if optional_identity(&source_path(workspace, &value, skill))?.as_ref()
            != Some(&skill.identity)
            || optional_identity(&target_path(workspace, skill))?.is_some()
        {
            return Err(AppError::system(
                "locked skill preservation is unconfirmed; workspace not cleared",
            ));
        }
    }
    value.phase = Phase::Rebuilding;
    save_owned(workspace, &mut value)
}

pub(super) async fn restore_locked_skills(
    preserved: &PreservedSkills,
    workspace: &Path,
) -> AppResult<()> {
    let PreservedSkills::Moved { handle, .. } = preserved else {
        return Ok(());
    };
    let Some(handle) = handle else {
        return Ok(());
    };
    let Some(StoredReceipt::Current(mut value)) =
        receipt::read(workspace, &preserve_receipt_path(workspace))?
    else {
        return Err(AppError::system(
            "preserve receipt disappeared before restore",
        ));
    };
    if value.operation_id != handle.operation_id {
        return Err(AppError::system(
            "late skill restore belongs to a different operation",
        ));
    }
    restore_entries(workspace, &mut value).await
}

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(super) mod test_gate;

#[cfg(test)]
mod concurrency_tests;

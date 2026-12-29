use super::*;
use crate::service::computer_ws::{create_workspace, helpers::now_nanos};

fn seed_locked_skill(workspace: &Path, name: &str, marker: &str) {
    let dir = workspace.join(".agents").join("skills").join(name);
    std::fs::create_dir_all(&dir).expect("skill dir");
    std::fs::write(dir.join(DYNAMIC_ADD_LOCK), b"").expect("lock");
    std::fs::write(dir.join("SKILL.md"), format!("# {marker}")).expect("content");
}

#[test]
fn preserve_receipt_atomic_write_failure_keeps_previous_receipt() {
    use std::io::Write as _;
    let root = tempfile::tempdir().expect("root");
    let path = root.path().join("receipt.json");
    std::fs::write(&path, b"previous-complete-receipt").unwrap();
    let result = publish_preserve_receipt(&path, |file| {
        file.write_all(b"partial-new-receipt")?;
        Err(std::io::Error::other("injected receipt writer failure"))
    });
    assert!(result.is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"previous-complete-receipt");
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn preserve_receipt_rejects_invalid_names_before_any_recovery_mutation() {
    let root = tempfile::tempdir().expect("root");
    let outside = root.path().join("outside");
    let invalid_names = [
        outside.to_string_lossy().into_owned(),
        "../outside".to_string(),
        "good/../outside".to_string(),
        "nested/skill".to_string(),
        "skill/".to_string(),
        String::new(),
        ".".to_string(),
        "..".to_string(),
    ];
    for (index, invalid_name) in invalid_names.into_iter().enumerate() {
        let workspace = root.path().join(format!("ws-{index}"));
        let area = preserve_area(&workspace);
        fs::create_dir_all(area.join("good")).await.unwrap();
        fs::write(area.join("good/SKILL.md"), b"only-good-copy")
            .await
            .unwrap();
        fs::create_dir_all(&outside).await.unwrap();
        fs::write(outside.join("sentinel"), b"outside-original")
            .await
            .unwrap();
        let receipt = PreserveReceipt {
            version: PRESERVE_RECEIPT_VERSION,
            operation_id: "invalid-name-fixture".into(),
            workspace_root: fs::canonicalize(&workspace)
                .await
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            skills: vec!["good".into(), invalid_name.clone()],
        };
        // Persist untrusted input directly: the normal writer must reject it.
        let original_receipt = serde_json::to_vec(&receipt).unwrap();
        fs::write(preserve_receipt_path(&workspace), &original_receipt)
            .await
            .unwrap();

        let result = resume_unfinished_preservation(&workspace).await;
        assert!(
            outside.join("sentinel").is_file(),
            "invalid receipt name {invalid_name:?} must not delete outside data"
        );
        assert_eq!(
            fs::read(outside.join("sentinel")).await.unwrap(),
            b"outside-original"
        );
        assert!(result.is_err(), "invalid name {invalid_name:?} must fail");
        assert_eq!(
            fs::read(area.join("good/SKILL.md")).await.unwrap(),
            b"only-good-copy",
            "the whole list must be validated before moving its first valid item"
        );
        assert_eq!(
            fs::read(preserve_receipt_path(&workspace)).await.unwrap(),
            original_receipt,
            "the original receipt must remain available for inspection"
        );
    }
}

#[tokio::test]
async fn preserve_receipt_keeps_source_when_target_is_an_unproven_directory() {
    let root = tempfile::tempdir().expect("root");
    let workspace = root.path().join("ws");
    seed_locked_skill(&workspace, "skill-a", "original");
    let preserved = preserve_locked_skills(&workspace.join(".agents/skills"), &workspace)
        .await
        .unwrap();
    drop(preserved);
    let original_receipt = fs::read(preserve_receipt_path(&workspace)).await.unwrap();
    let target = workspace.join(".agents/skills/skill-a");
    fs::create_dir_all(&target).await.unwrap();
    fs::write(target.join("SKILL.md"), b"foreign-directory")
        .await
        .unwrap();

    let result = resume_unfinished_preservation(&workspace).await;
    assert!(
        result.is_err(),
        "an arbitrary directory is not a restore receipt"
    );
    assert_eq!(
        fs::read(preserved_skill_path(&workspace, "skill-a").join("SKILL.md"))
            .await
            .unwrap(),
        b"# original",
        "the only original copy must not be deleted"
    );
    assert_eq!(
        fs::read(target.join("SKILL.md")).await.unwrap(),
        b"foreign-directory"
    );
    assert_eq!(
        fs::read(preserve_receipt_path(&workspace)).await.unwrap(),
        original_receipt
    );
}

#[tokio::test]
async fn preserve_receipt_keeps_evidence_when_both_skill_copies_are_missing() {
    let root = tempfile::tempdir().expect("root");
    let workspace = root.path().join("ws");
    seed_locked_skill(&workspace, "skill-a", "original");
    let preserved = preserve_locked_skills(&workspace.join(".agents/skills"), &workspace)
        .await
        .unwrap();
    drop(preserved);
    let original_receipt = fs::read(preserve_receipt_path(&workspace)).await.unwrap();
    fs::remove_dir_all(preserved_skill_path(&workspace, "skill-a"))
        .await
        .unwrap();

    let result = resume_unfinished_preservation(&workspace).await;
    assert!(
        result.is_err(),
        "missing both copies cannot mean recovery succeeded"
    );
    assert_eq!(
        fs::read(preserve_receipt_path(&workspace)).await.unwrap(),
        original_receipt,
        "missing evidence must not be discarded"
    );
    assert!(preserve_area(&workspace).is_dir());
}

#[tokio::test]
async fn preserve_receipt_keeps_truncated_input_and_preserved_skill() {
    let root = tempfile::tempdir().expect("root");
    let workspace = root.path().join("ws");
    seed_locked_skill(&workspace, "skill-a", "original");
    let preserved = preserve_locked_skills(&workspace.join(".agents/skills"), &workspace)
        .await
        .unwrap();
    drop(preserved);
    let preserved_path = preserved_skill_path(&workspace, "skill-a");
    let truncated = br#"{"version":1,"skills":["skill-a""#;
    fs::write(preserve_receipt_path(&workspace), truncated)
        .await
        .unwrap();

    let error = resume_unfinished_preservation(&workspace)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("invalid preserve receipt"));
    assert_eq!(
        fs::read(preserve_receipt_path(&workspace)).await.unwrap(),
        truncated
    );
    assert_eq!(
        fs::read(preserved_path.join("SKILL.md")).await.unwrap(),
        b"# original"
    );
}

/// P1-2 反例(中断恢复闭环): preserve 完成、restore 被取消（模拟进程中断/
/// 请求取消）后, 原入口重试 `create_workspace` 必须凭持久回执恢复**全部**
/// 技能。修复前的实现入口只扫描当前 skills/, 重试返回成功而唯一副本留在
/// 不可达的随机目录（Codex remaining-data-protection.md §1 源码分析）。
#[tokio::test]
async fn interrupted_preservation_resumes_on_reentry() {
    let parent = tempfile::tempdir().expect("parent");
    let workspace = parent.path().join("ws");
    seed_locked_skill(&workspace, "skill-a", "a-original");
    seed_locked_skill(&workspace, "skill-b", "b-original");

    // preserve 完成（回执+两份副本就位）, 然后模拟中断: 不再 restore。
    let preserved = preserve_locked_skills(&workspace.join(".agents").join("skills"), &workspace)
        .await
        .expect("preserve");
    for name in ["skill-a", "skill-b"] {
        assert!(
            !workspace.join(".agents").join("skills").join(name).exists(),
            "{name} must have moved into the preserve area"
        );
    }
    assert!(
        preserve_receipt_path(&workspace).is_file(),
        "receipt must be durable before any move"
    );
    assert!(
        !workspace
            .join(".agents")
            .join("skills")
            .join("skill-a")
            .exists()
    );
    drop(preserved); // guard drop 不删除（FS-05 语义保持）

    // 重试入口（等价于新进程对同一工作区调用 create_workspace 的前置步骤）
    resume_unfinished_preservation(&workspace)
        .await
        .expect("resume must complete the interrupted preservation");

    let skills = workspace.join(".agents").join("skills");
    for (name, marker) in [("skill-a", "a-original"), ("skill-b", "b-original")] {
        let restored = skills.join(name);
        assert!(
            restored.join(DYNAMIC_ADD_LOCK).is_file(),
            "{name} lock restored"
        );
        assert_eq!(
            fs::read_to_string(restored.join("SKILL.md")).await.unwrap(),
            format!("# {marker}"),
            "{name} content restored losslessly"
        );
    }
    assert!(
        !preserve_receipt_path(&workspace).exists(),
        "confirmed receipt must be cleaned"
    );
    assert!(
        !preserve_area(&workspace).exists(),
        "confirmed area must be cleaned"
    );
}

/// P1-2 反例(部分恢复幂等续行): skill-a 已恢复、skill-b 因目标被占失败 →
/// 清除冲突后原入口重试: 全部恢复, 且已恢复的 skill-a 内容**不被覆盖**。
#[tokio::test]
async fn partial_restore_resumes_idempotently_without_overwrite() {
    let parent = tempfile::tempdir().expect("parent");
    let workspace = parent.path().join("ws");
    seed_locked_skill(&workspace, "skill-a", "a-original");
    seed_locked_skill(&workspace, "skill-b", "b-original");
    let preserved = preserve_locked_skills(&workspace.join(".agents").join("skills"), &workspace)
        .await
        .expect("preserve");

    // 第一次 restore: skill-a 成功; skill-b 目标被普通文件占用 → 失败。
    fs::write(
        workspace.join(".agents").join("skills").join("skill-b"),
        b"placeholder",
    )
    .await
    .expect("placeholder");
    assert!(
        restore_locked_skills(&preserved, &workspace).await.is_err(),
        "occupied target must fail the first restore"
    );
    // skill-a 已回到权威位; 失败后回执与 skill-b 副本必须保留。
    assert!(preserve_receipt_path(&workspace).is_file());
    assert!(
        preserved_skill_path(&workspace, "skill-b")
            .join("SKILL.md")
            .is_file()
    );

    // 清除冲突 → 原入口重试: skill-b 恢复, skill-a 保持第一次恢复的内容。
    fs::remove_file(workspace.join(".agents").join("skills").join("skill-b"))
        .await
        .expect("clear placeholder");
    resume_unfinished_preservation(&workspace)
        .await
        .expect("retry must finish the remaining skill");
    let skills = workspace.join(".agents").join("skills");
    assert_eq!(
        fs::read_to_string(skills.join("skill-a/SKILL.md"))
            .await
            .unwrap(),
        "# a-original",
        "already-restored skill must not be overwritten"
    );
    assert_eq!(
        fs::read_to_string(skills.join("skill-b/SKILL.md"))
            .await
            .unwrap(),
        "# b-original"
    );
    assert!(!preserve_receipt_path(&workspace).exists());
}

/// P1-2 反例(preserve 中途失败精确续行): 回执含两项, 第一项已移入保留区、
/// 第二项仍在原位（第二项 move 失败的中断态）。续行必须两项都落回权威位:
/// 保留区副本搬回 + 原位项视为已恢复, 不重复移动、不丢失。
#[tokio::test]
async fn failed_second_preserve_resumes_exactly() {
    let parent = tempfile::tempdir().expect("parent");
    let workspace = parent.path().join("ws");
    seed_locked_skill(&workspace, "skill-a", "a-original");
    seed_locked_skill(&workspace, "skill-b", "b-original");

    // 手工构造"第二项 preserve 失败"的持久中断态: 回执记录两项,
    // 仅 skill-a 实际移入保留区; skill-b 留在 skills/ 原位。
    let area = preserve_area(&workspace);
    fs::create_dir_all(&area).await.expect("area");
    let skills = workspace.join(".agents").join("skills");
    fs::rename(skills.join("skill-a"), area.join("skill-a"))
        .await
        .expect("move first");
    let canonical = fs::canonicalize(&workspace).await.unwrap();
    persist_receipt(
        &workspace,
        &PreserveReceipt {
            version: PRESERVE_RECEIPT_VERSION,
            operation_id: "op".into(),
            workspace_root: canonical.to_string_lossy().into_owned(),
            skills: vec!["skill-a".into(), "skill-b".into()],
        },
    )
    .await
    .expect("receipt");

    resume_unfinished_preservation(&workspace)
        .await
        .expect("resume from exact receipt");

    assert_eq!(
        fs::read_to_string(skills.join("skill-a/SKILL.md"))
            .await
            .unwrap(),
        "# a-original",
        "moved copy must come back from the preserve area"
    );
    assert_eq!(
        fs::read_to_string(skills.join("skill-b/SKILL.md"))
            .await
            .unwrap(),
        "# b-original",
        "in-place item must stay authoritative"
    );
    assert!(!preserve_receipt_path(&workspace).exists());
}

/// P1-2 反例(两请求竞争): 同一工作区并发 create_workspace 不得互相删除
/// 保留来源或重复宣称完成——进程内按工作区互斥串行化。
#[tokio::test]
async fn concurrent_reentry_keeps_single_copy_and_completes() {
    let parent = tempfile::tempdir().expect("parent");
    let workspace = parent.path().join("ws");
    seed_locked_skill(&workspace, "skill-a", "a-original");

    let (first, second) = tokio::join!(
        create_workspace(&workspace, None, Vec::new(), None, None),
        create_workspace(&workspace, None, Vec::new(), None, None),
    );
    first.expect("first create succeeds");
    second.expect("serialized second create succeeds");
    let skill = workspace.join(".agents").join("skills").join("skill-a");
    assert_eq!(
        fs::read_to_string(skill.join("SKILL.md")).await.unwrap(),
        "# a-original",
        "exactly one authoritative copy survives the race"
    );
    assert!(!preserve_receipt_path(&workspace).exists());
    assert!(!preserve_area(&workspace).exists());
}

/// 现场反例: 工作区所在文件系统 (NFS、FUSE 等) 拒绝 renameat2(RENAME_NOREPLACE)
/// 时, 重建改走原地保留: 带锁技能不被移动 (不经过正式路径的非原子 rename),
/// 非锁条目被清掉, 不产生保留回执/保留区, 也不留下中间态。
#[cfg(target_os = "linux")]
#[tokio::test]
async fn refused_noreplace_flag_keeps_locked_skills_in_place() {
    let parent = tempfile::tempdir().expect("parent");
    let workspace = parent.path().join("ws");
    fs::create_dir_all(&workspace).await.unwrap();
    seed_locked_skill(&workspace, "archive-and-memory", "keep-me");
    let stale = workspace.join(".agents").join("skills").join("stale-skill");
    fs::create_dir_all(&stale).await.unwrap();
    fs::write(stale.join("SKILL.md"), b"# stale").await.unwrap();
    let _unsupported = test_gate::unsupported_noreplace(&workspace);

    create_workspace(&workspace, None, Vec::new(), None, None)
        .await
        .expect("rebuild must complete through the in-place path");

    let skill = workspace
        .join(".agents")
        .join("skills")
        .join("archive-and-memory");
    assert!(
        skill.join(DYNAMIC_ADD_LOCK).is_file(),
        "dynamically added skill keeps its lock marker"
    );
    assert_eq!(
        fs::read_to_string(skill.join("SKILL.md")).await.unwrap(),
        "# keep-me"
    );
    assert!(
        !stale.exists(),
        "non-locked entries must still be cleared during rebuild"
    );
    assert!(
        !preserve_receipt_path(&workspace).exists(),
        "in-place path must not leave a preservation receipt"
    );
    assert!(
        !preserve_area(&workspace).exists(),
        "in-place path must not create a preservation area"
    );
    let mut remaining: Vec<String> = Vec::new();
    let mut entries = fs::read_dir(workspace.join(".agents").join("skills"))
        .await
        .unwrap();
    while let Some(entry) = entries.next_entry().await.unwrap() {
        remaining.push(entry.file_name().to_string_lossy().into_owned());
    }
    remaining.sort();
    assert_eq!(remaining, ["archive-and-memory"]);
}

#[tokio::test]
async fn create_workspace_writes_agents_skills() {
    let tmp = std::env::temp_dir().join(format!("fs_cw_{}", now_nanos()));
    let res = create_workspace(&tmp, None, Vec::new(), None, None)
        .await
        .unwrap();
    assert!(tmp.join(".agents").join("skills").is_dir());
    assert!(tmp.join(".agents").join("agents").is_dir());
    // 无 file → 早退 message
    assert!(res.message.contains("no uploaded file"));
    // syncAgents 镜像目录 (grok/pi 临时屏蔽, 不再创建)
    assert!(tmp.join(".claude").join("skills").is_dir());
    assert!(tmp.join(".opencode").join("skills").is_dir());
    assert!(tmp.join(".nuwax-harness").join("skills").is_dir());
    assert!(!tmp.join(".grok").join("skills").exists());
    assert!(!tmp.join(".pi").join("skills").exists());
    // sync_agents 写版本 marker (启动 reconciler 据此 O(1) 判断是否需补 sync)
    assert!(tmp.join(".agents").join(".sync_version").is_file());
    drop(fs::remove_dir_all(&tmp).await);
}

#[cfg(target_os = "linux")]
async fn sorted_names(dir: &Path) -> Vec<String> {
    let mut names = Vec::new();
    let mut entries = fs::read_dir(dir).await.unwrap();
    while let Some(entry) = entries.next_entry().await.unwrap() {
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    names
}

/// 原地保留下，可见的 `.agents/skills` 路径在扫描后被换绑（指向工作区外）：
/// 公开入口必须在清理前停止，原目录内容不变，外部目录不读不写。
#[cfg(target_os = "linux")]
#[tokio::test]
async fn in_place_rebuild_stops_when_skills_path_is_rebound() {
    let parent = tempfile::tempdir().expect("parent");
    let workspace = parent.path().join("ws");
    let outside = parent.path().join("outside");
    fs::create_dir_all(&outside).await.unwrap();
    fs::write(outside.join("sentinel"), b"keep").await.unwrap();
    fs::create_dir_all(outside.join("foreign-skill"))
        .await
        .unwrap();
    fs::write(outside.join("foreign-skill/SKILL.md"), b"# foreign")
        .await
        .unwrap();
    seed_locked_skill(&workspace, "locked-skill", "keep-me");
    let stale = workspace.join(".agents/skills/stale-skill");
    fs::create_dir_all(&stale).await.unwrap();
    fs::write(stale.join("SKILL.md"), b"# stale").await.unwrap();
    let _unsupported = test_gate::unsupported_noreplace(&workspace);
    let gate = test_gate::register(&workspace);

    let ws = workspace.clone();
    let operation =
        tokio::spawn(async move { create_workspace(&ws, None, Vec::new(), None, None).await });
    gate.entered().await;
    // Rebind the visible path after the scan and before the rebuild.
    std::fs::rename(
        workspace.join(".agents/skills"),
        workspace.join(".agents/skills-orig"),
    )
    .unwrap();
    std::os::unix::fs::symlink(&outside, workspace.join(".agents/skills")).unwrap();
    gate.release();
    let result = match operation.await.unwrap() {
        Ok(_) => panic!("a rebound skills path must stop the rebuild"),
        Err(error) => error,
    };
    assert!(result.to_string().contains("binding changed"), "{result}");

    // The captured directory was left untouched and nothing was cleared.
    assert!(
        workspace
            .join(".agents/skills-orig/stale-skill/SKILL.md")
            .is_file()
    );
    assert!(
        workspace
            .join(".agents/skills-orig/locked-skill")
            .join(DYNAMIC_ADD_LOCK)
            .is_file()
    );
    // The rebound target was neither modified nor read into the mirrors.
    assert_eq!(sorted_names(&outside).await, ["foreign-skill", "sentinel"]);
    assert_eq!(
        fs::read(outside.join("foreign-skill/SKILL.md"))
            .await
            .unwrap(),
        b"# foreign"
    );
    assert!(!workspace.join(".claude/skills/foreign-skill").exists());
}

/// 原地保留下，安装与同步按路径进行；若在成功返回前路径被换绑，入口不得报告成功。
#[cfg(target_os = "linux")]
#[tokio::test]
async fn in_place_success_requires_the_bound_skills_path() {
    let parent = tempfile::tempdir().expect("parent");
    let workspace = parent.path().join("ws");
    let outside = parent.path().join("outside");
    fs::create_dir_all(&outside).await.unwrap();
    seed_locked_skill(&workspace, "locked-skill", "keep-me");
    let _unsupported = test_gate::unsupported_noreplace(&workspace);
    let gate = test_gate::register_after_sync(&workspace);

    let ws = workspace.clone();
    let operation =
        tokio::spawn(async move { create_workspace(&ws, None, Vec::new(), None, None).await });
    gate.entered().await;
    std::fs::rename(
        workspace.join(".agents/skills"),
        workspace.join(".agents/skills-orig"),
    )
    .unwrap();
    std::os::unix::fs::symlink(&outside, workspace.join(".agents/skills")).unwrap();
    gate.release();
    assert!(
        operation.await.unwrap().is_err(),
        "a rebound skills path must not be reported as success"
    );
    assert!(
        workspace
            .join(".agents/skills-orig/locked-skill")
            .join(DYNAMIC_ADD_LOCK)
            .is_file()
    );
    assert_eq!(sorted_names(&outside).await, Vec::<String>::new());
}

/// 扫描后条目发生变化（加锁、身份变化、新条目）时原地清理必须停止，
/// 只删除当前确认未加锁且身份与扫描一致的条目。
#[cfg(target_os = "linux")]
#[tokio::test]
async fn in_place_clear_stops_when_entries_change_after_scan() {
    let parent = tempfile::tempdir().expect("parent");
    let seed = |name: &str| {
        let workspace = parent.path().join(name);
        seed_locked_skill(&workspace, "locked-skill", "keep-me");
        let stale = workspace.join(".agents/skills/stale-skill");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join("SKILL.md"), b"# stale").unwrap();
        workspace
    };

    // A skill that gained a lock marker after the scan is kept.
    let workspace = seed("gained-lock");
    let _unsupported = test_gate::unsupported_noreplace(&workspace);
    let preserved = preserve_locked_skills(&workspace.join(".agents/skills"), &workspace)
        .await
        .unwrap();
    assert!(preserved.in_place());
    std::fs::write(
        workspace
            .join(".agents/skills/stale-skill")
            .join(DYNAMIC_ADD_LOCK),
        b"",
    )
    .unwrap();
    let error = match clear_skills_except_locked(&preserved, &workspace).await {
        Ok(()) => panic!("a skill that gained a lock marker must stop the clear"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("gained a lock marker"),
        "{error}"
    );
    assert!(
        workspace
            .join(".agents/skills/stale-skill/SKILL.md")
            .is_file()
    );
    assert!(
        workspace
            .join(".agents/skills/locked-skill")
            .join(DYNAMIC_ADD_LOCK)
            .is_file()
    );

    // A skill replaced after the scan is kept. The replacement is created
    // while the original inode is still allocated (rename first, delete
    // last): ext4 hands a freed inode number straight back out, so a
    // delete-then-create replacement can be indistinguishable by identity and
    // is then treated as the same (unlocked) entry.
    let workspace = seed("replaced");
    let _unsupported = test_gate::unsupported_noreplace(&workspace);
    let preserved = preserve_locked_skills(&workspace.join(".agents/skills"), &workspace)
        .await
        .unwrap();
    let stale = workspace.join(".agents/skills/stale-skill");
    let original = workspace.join(".agents/skills/.stale-original");
    std::fs::rename(&stale, &original).unwrap();
    std::fs::create_dir_all(&stale).unwrap();
    std::fs::write(stale.join("SKILL.md"), b"# replacement").unwrap();
    std::fs::remove_dir_all(&original).unwrap();
    let error = match clear_skills_except_locked(&preserved, &workspace).await {
        Ok(()) => panic!("a replaced skill must stop the clear"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("changed since the scan"),
        "{error}"
    );
    assert_eq!(
        std::fs::read_to_string(stale.join("SKILL.md")).unwrap(),
        "# replacement"
    );

    // An entry that appeared after the scan is kept.
    let workspace = seed("appeared");
    let _unsupported = test_gate::unsupported_noreplace(&workspace);
    let preserved = preserve_locked_skills(&workspace.join(".agents/skills"), &workspace)
        .await
        .unwrap();
    // A brand-new entry appears after the scan snapshot.
    let fresh = workspace.join(".agents/skills/fresh-skill");
    std::fs::create_dir_all(&fresh).unwrap();
    std::fs::write(fresh.join("SKILL.md"), b"# fresh").unwrap();
    let error = match clear_skills_except_locked(&preserved, &workspace).await {
        Ok(()) => panic!("an entry that appeared after the scan must stop the clear"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("appeared after the scan"),
        "{error}"
    );
    assert!(fresh.join("SKILL.md").is_file());
}

/// `.agents/skills` 是符号链接时拒绝扫描/清理，不跟随到工作区外。
#[cfg(unix)]
#[tokio::test]
async fn in_place_preservation_refuses_a_symlinked_skills_directory() {
    let parent = tempfile::tempdir().expect("parent");
    let workspace = parent.path().join("ws");
    let outside = parent.path().join("outside");
    fs::create_dir_all(&outside).await.unwrap();
    fs::write(outside.join("sentinel"), b"keep").await.unwrap();
    fs::create_dir_all(outside.join("foreign-skill"))
        .await
        .unwrap();
    fs::create_dir_all(workspace.join(".agents")).await.unwrap();
    std::os::unix::fs::symlink(&outside, workspace.join(".agents/skills")).unwrap();

    let error = match create_workspace(&workspace, None, Vec::new(), None, None).await {
        Err(error) => error,
        Ok(_) => panic!("a symlinked skills directory must be refused"),
    };
    assert!(
        error.to_string().contains("skills directory"),
        "unexpected error: {error}"
    );
    assert_eq!(fs::read(outside.join("sentinel")).await.unwrap(), b"keep");
    assert!(outside.join("foreign-skill").is_dir());
}

/// 旧回执（唯一副本已在保留区）+ 环境仍拒绝 RENAME_NOREPLACE：
/// 入口安全停住，保留副本与回执；解除拒绝后原入口自动收尾并恢复正常。
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
#[tokio::test]
async fn legacy_receipt_with_preserved_copy_stops_safely_when_noreplace_refused() {
    let parent = tempfile::tempdir().expect("parent");
    let workspace = parent.path().join("ws");
    seed_locked_skill(&workspace, "skill-a", "keep-me");

    // Simulate an interrupted move-based preservation: the only copy sits in
    // the preserve area behind a durable receipt.
    let preserved = preserve_locked_skills(&workspace.join(".agents/skills"), &workspace)
        .await
        .expect("move-based preserve");
    assert!(!preserved.in_place());
    drop(preserved);
    let preserved_copy = preserved_skill_path(&workspace, "skill-a");

    let _unsupported = test_gate::unsupported_noreplace(&workspace);
    let strict = test_gate::refuse_strict_rename(&workspace);
    let error = match create_workspace(&workspace, None, Vec::new(), None, None).await {
        Err(error) => error,
        Ok(_) => panic!("resume must stop safely while the flag is refused"),
    };
    assert!(error.to_string().contains("os error 22"), "{error}");

    // Evidence retained: receipt (advanced to the restore phase), preserved
    // copy intact, and no live copy was created.
    let receipt = fs::read_to_string(preserve_receipt_path(&workspace))
        .await
        .unwrap();
    assert!(
        receipt.contains("\"phase\":\"restoring\""),
        "receipt must be retained in the restore phase: {receipt}"
    );
    assert_eq!(
        fs::read(preserved_copy.join("SKILL.md")).await.unwrap(),
        b"# keep-me"
    );
    assert!(!workspace.join(".agents/skills/skill-a").exists());

    // Once the storage accepts the flag again, the original entry finishes.
    drop(strict);
    drop(_unsupported);
    create_workspace(&workspace, None, Vec::new(), None, None)
        .await
        .expect("retry must finish the interrupted recovery");
    let restored = workspace.join(".agents/skills/skill-a");
    assert!(restored.join(DYNAMIC_ADD_LOCK).is_file());
    assert_eq!(
        fs::read_to_string(restored.join("SKILL.md")).await.unwrap(),
        "# keep-me"
    );
    assert!(!preserve_receipt_path(&workspace).exists());
}

/// 非 Linux Unix 没有 procfs，无法把后续安装/同步固定到绑定的目录句柄：
/// 存储拒绝 RENAME_NOREPLACE 时原地保留必须明确拒绝，而不是跑更弱的保证。
/// 注入钩子只在支持原子调用的平台定义（macOS/iOS 本地文件系统本身支持该
/// flag，用钩子模拟存储拒绝）；FreeBSD 的探测天然返回 false，无需注入。
#[cfg(any(target_os = "macos", target_os = "ios"))]
#[tokio::test]
async fn in_place_rebuild_is_refused_outside_linux() {
    let parent = tempfile::tempdir().expect("parent");
    let workspace = parent.path().join("ws");
    seed_locked_skill(&workspace, "skill-a", "keep-me");
    let _unsupported = test_gate::unsupported_noreplace(&workspace);
    let error = match create_workspace(&workspace, None, Vec::new(), None, None).await {
        Ok(_) => panic!("in-place rebuild must be refused where it cannot be pinned"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("only supported on Linux"),
        "{error}"
    );
    assert!(
        workspace
            .join(".agents/skills/skill-a")
            .join(DYNAMIC_ADD_LOCK)
            .is_file()
    );
    assert!(!preserve_receipt_path(&workspace).exists());
}

/// Linux：清理后、安装与同步进行期间把可见路径换绑到工作区外。安装与同步必须
/// 仍作用于绑定的目录对象（外部目录不读不写），且入口不报告成功。
#[cfg(target_os = "linux")]
#[tokio::test]
async fn in_place_install_and_sync_use_the_bound_directory() {
    let parent = tempfile::tempdir().expect("parent");
    let workspace = parent.path().join("ws");
    let outside = parent.path().join("outside");
    fs::create_dir_all(&outside).await.unwrap();
    fs::write(outside.join("sentinel"), b"keep").await.unwrap();
    seed_locked_skill(&workspace, "locked-skill", "keep-me");
    let _unsupported = test_gate::unsupported_noreplace(&workspace);
    let gate = test_gate::register_after_clear(&workspace);

    let ws = workspace.clone();
    let operation =
        tokio::spawn(async move { create_workspace(&ws, None, Vec::new(), None, None).await });
    gate.entered().await;
    std::fs::rename(
        workspace.join(".agents/skills"),
        workspace.join(".agents/skills-orig"),
    )
    .unwrap();
    std::os::unix::fs::symlink(&outside, workspace.join(".agents/skills")).unwrap();
    gate.release();
    assert!(
        operation.await.unwrap().is_err(),
        "a rebound skills path must not be reported as success"
    );
    // The fan-out read the bound directory, not the rebound target.
    assert!(
        workspace
            .join(".claude/skills/locked-skill")
            .join(DYNAMIC_ADD_LOCK)
            .is_file(),
        "sync must read from the bound directory"
    );
    assert!(
        workspace
            .join(".agents/skills-orig/locked-skill")
            .join(DYNAMIC_ADD_LOCK)
            .is_file()
    );
    assert_eq!(sorted_names(&outside).await, ["sentinel"]);
}

/// remove_tree_at 只清空"打开后身份仍等于期望值、且（顶层）仍无锁标记"的对象。
#[cfg(target_os = "linux")]
#[test]
fn remove_tree_at_refuses_replaced_or_newly_locked_objects() {
    use std::ffi::OsStr;
    let parent = tempfile::tempdir().unwrap();
    let skill = parent.path().join("skill");
    std::fs::create_dir_all(skill.join("inner")).unwrap();
    std::fs::write(skill.join("inner/f"), b"x").unwrap();
    let dir = std::fs::File::open(parent.path()).unwrap();
    let skill_identity = identity(&skill, true).unwrap();

    // Wrong expected identity: nothing is removed.
    let other = parent.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    let wrong = identity(&other, true).unwrap();
    assert!(
        remove_tree_at(&dir, OsStr::new("skill"), wrong.clone(), true).is_err(),
        "a directory that is not the expected object must be kept"
    );
    assert!(skill.join("inner/f").is_file());
    std::fs::remove_dir(&other).unwrap();

    // A lock marker inside the opened top-level skill stops the removal.
    std::fs::write(skill.join(DYNAMIC_ADD_LOCK), b"").unwrap();
    let error =
        remove_tree_at(&dir, OsStr::new("skill"), skill_identity.clone(), true).unwrap_err();
    assert!(error.to_string().contains("lock marker"), "{error}");
    assert!(skill.join("inner/f").is_file());
    std::fs::remove_file(skill.join(DYNAMIC_ADD_LOCK)).unwrap();

    // Unchanged and unlocked: emptied and removed.
    remove_tree_at(&dir, OsStr::new("skill"), skill_identity, true).unwrap();
    assert!(!skill.exists());

    // Regular files and links are unlinked only when the object under the name
    // is still `expected`; a type change shows up as a different identity.
    let own_identity = |path: &Path| {
        use std::os::unix::fs::MetadataExt as _;
        let metadata = std::fs::symlink_metadata(path).unwrap();
        DirectoryIdentity::Unix {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    };
    let note = parent.path().join("note.txt");
    std::fs::write(&note, b"notes").unwrap();
    assert!(
        remove_tree_at(&dir, OsStr::new("note.txt"), wrong.clone(), false).is_err(),
        "a file that is not the expected object must be kept"
    );
    assert_eq!(std::fs::read_to_string(&note).unwrap(), "notes");
    remove_tree_at(&dir, OsStr::new("note.txt"), own_identity(&note), false).unwrap();
    assert!(!note.exists());

    // A directory scanned earlier that became a regular file is kept.
    let swapped = parent.path().join("swapped");
    std::fs::create_dir_all(&swapped).unwrap();
    let swapped_dir_identity = own_identity(&swapped);
    let swapped_dir = parent.path().join("swapped-dir");
    std::fs::rename(&swapped, &swapped_dir).unwrap();
    std::fs::write(&swapped, b"now a file").unwrap();
    std::fs::remove_dir(&swapped_dir).unwrap();
    assert!(remove_tree_at(&dir, OsStr::new("swapped"), swapped_dir_identity, true).is_err());
    assert_eq!(std::fs::read_to_string(&swapped).unwrap(), "now a file");

    // A link is unlinked by its own identity; the target is never followed.
    std::fs::create_dir_all(skill.join("inner")).unwrap();
    std::fs::write(skill.join("inner/f"), b"x").unwrap();
    let alias = parent.path().join("alias");
    std::os::unix::fs::symlink("skill", &alias).unwrap();
    assert!(
        remove_tree_at(&dir, OsStr::new("alias"), own_identity(&skill), false).is_err(),
        "the link's target identity must not be accepted for the link"
    );
    assert!(alias.symlink_metadata().unwrap().file_type().is_symlink());
    remove_tree_at(&dir, OsStr::new("alias"), own_identity(&alias), false).unwrap();
    assert!(!alias.exists());
    assert!(skill.join("inner/f").is_file());
}

/// 非 Linux 平台的路径分支：身份按条目实际类型核验。普通文件不会因目录身份
/// 校验而失败；扫描后加锁的条目停止清理。
#[cfg(not(target_os = "linux"))]
#[tokio::test]
async fn path_clear_verifies_identity_by_entry_type() {
    let parent = tempfile::tempdir().expect("parent");
    let workspace = parent.path().join("ws");
    seed_locked_skill(&workspace, "locked-skill", "keep-me");
    let file = workspace.join(".agents/skills/README.txt");
    fs::write(&file, b"notes").await.unwrap();
    let scanned = scan_skills_path(&workspace.join(".agents/skills"))
        .await
        .unwrap();
    let preserved = PreservedSkills::InPlace {
        dir_identity: identity(&workspace.join(".agents/skills"), true).unwrap(),
        entries: scanned,
    };
    clear_skills_except_locked(&preserved, &workspace)
        .await
        .expect("a regular file next to a locked skill must be cleared");
    assert!(!file.exists());
    assert!(
        workspace
            .join(".agents/skills/locked-skill")
            .join(DYNAMIC_ADD_LOCK)
            .is_file()
    );

    // A skill that gained a lock marker after the scan stops the clear.
    let workspace = parent.path().join("ws-gained");
    seed_locked_skill(&workspace, "locked-skill", "keep-me");
    let stale = workspace.join(".agents/skills/stale-skill");
    fs::create_dir_all(&stale).await.unwrap();
    fs::write(stale.join("SKILL.md"), b"# stale").await.unwrap();
    let scanned = scan_skills_path(&workspace.join(".agents/skills"))
        .await
        .unwrap();
    let preserved = PreservedSkills::InPlace {
        dir_identity: identity(&workspace.join(".agents/skills"), true).unwrap(),
        entries: scanned,
    };
    fs::write(stale.join(DYNAMIC_ADD_LOCK), b"").await.unwrap();
    let error = match clear_skills_except_locked(&preserved, &workspace).await {
        Ok(()) => panic!("a skill that gained a lock marker must stop the clear"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("gained a lock marker"),
        "{error}"
    );
    assert!(stale.join("SKILL.md").is_file());
}

/// Linux：ZIP 安装同样经过绑定句柄的 procfs 路径（rename 到 /proc/self/fd/N/<name>）。
/// 清理后把可见路径换绑到工作区外：zip 中的 skill 必须落到绑定的目录对象，外部目录不写，
/// 入口不报告成功。
#[cfg(target_os = "linux")]
#[tokio::test]
async fn in_place_zip_install_targets_the_bound_directory() {
    use std::io::Write as _;

    let parent = tempfile::tempdir().expect("parent");
    let workspace = parent.path().join("ws");
    let outside = parent.path().join("outside");
    fs::create_dir_all(&outside).await.unwrap();
    seed_locked_skill(&workspace, "locked-skill", "keep-me");
    let _unsupported = test_gate::unsupported_noreplace(&workspace);
    let gate = test_gate::register_after_clear(&workspace);

    let mut buf = std::io::Cursor::new(Vec::new());
    let mut archive = zip::ZipWriter::new(&mut buf);
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    archive
        .start_file("skills/zipped-skill/SKILL.md", options)
        .unwrap();
    archive.write_all(b"# zipped").unwrap();
    archive.finish().unwrap();
    let zip_path = parent.path().join("upload.zip");
    std::fs::write(&zip_path, buf.into_inner()).unwrap();

    let ws = workspace.clone();
    let operation = tokio::spawn(async move {
        create_workspace(&ws, Some(&zip_path), Vec::new(), None, None).await
    });
    gate.entered().await;
    std::fs::rename(
        workspace.join(".agents/skills"),
        workspace.join(".agents/skills-orig"),
    )
    .unwrap();
    std::os::unix::fs::symlink(&outside, workspace.join(".agents/skills")).unwrap();
    gate.release();
    assert!(
        operation.await.unwrap().is_err(),
        "a rebound skills path must not be reported as success"
    );

    // The zip landed in the bound directory; the fan-out read it from there.
    let bound = workspace.join(".agents/skills-orig");
    assert_eq!(
        std::fs::read_to_string(bound.join("zipped-skill/SKILL.md")).unwrap(),
        "# zipped"
    );
    assert!(bound.join("locked-skill").join(DYNAMIC_ADD_LOCK).is_file());
    assert!(
        workspace
            .join(".claude/skills/zipped-skill/SKILL.md")
            .is_file(),
        "sync must read the installed skill from the bound directory"
    );
    assert_eq!(sorted_names(&outside).await, Vec::<String>::new());
}

/// 非 Linux Unix 的路径分支：无法读取身份的链接条目保留并明确报错，不跟随、不删除。
#[cfg(all(unix, not(target_os = "linux")))]
#[tokio::test]
async fn path_clear_retains_an_unverifiable_link() {
    let parent = tempfile::tempdir().expect("parent");
    let workspace = parent.path().join("ws-link");
    seed_locked_skill(&workspace, "locked-skill", "keep-me");
    let alias = workspace.join(".agents/skills/alias");
    std::os::unix::fs::symlink("locked-skill", &alias).unwrap();
    let scanned = scan_skills_path(&workspace.join(".agents/skills"))
        .await
        .unwrap();
    let preserved = PreservedSkills::InPlace {
        dir_identity: identity(&workspace.join(".agents/skills"), true).unwrap(),
        entries: scanned,
    };
    let error = match clear_skills_except_locked(&preserved, &workspace).await {
        Ok(()) => panic!("an unverifiable entry must stop the clear"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("cannot be verified"), "{error}");
    assert!(
        std::fs::symlink_metadata(&alias)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(
        workspace
            .join(".agents/skills/locked-skill")
            .join(DYNAMIC_ADD_LOCK)
            .is_file()
    );
}

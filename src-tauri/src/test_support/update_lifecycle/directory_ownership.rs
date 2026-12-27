use super::*;

#[tokio::test]
async fn native_normalized_batch_rejects_both_orders_before_writes() {
    let fixture = project_with_old_accented_skill().await;
    let root = fixture.project_path.join(".agents/skills");
    let lock = fixture.project_path.join("skills-lock.json");
    let old = root.join("unnamed-skill/SKILL.md");
    let original = fs::read(&lock).unwrap();
    let contents = fs::read(&old).unwrap();
    for names in [[DECOMPOSED_NAME, "é"], ["é", DECOMPOSED_NAME]] {
        let result = fixture.try_install_names("main", &names, true).await;
        assert!(matches!(result, Err(AppError::SkillDirectoryConflict {
            existing: false, directory, ..
        }) if directory == "é"));
        assert_eq!(fs::read(&lock).unwrap(), original);
        assert_eq!(fs::read(&old).unwrap(), contents);
        assert!(!root.join("é").exists());
    }
}

#[tokio::test]
async fn native_normalized_alias_cannot_claim_another_installation_record() {
    let fixture = project_with_old_accented_skill().await;
    let root = fixture.project_path.join(".agents/skills");
    write_named_skill(&root.join("é"), DECOMPOSED_NAME);
    let lock = fixture.project_path.join("skills-lock.json");
    let original = fs::read(&lock).unwrap();
    let context = fixture.context();
    let remove = RemoveService::new(
        fixture.facts.clone(),
        fixture.targets.clone(),
        fixture.executor(),
        Arc::new(EmptyLibraryCandidateSource),
    );
    assert!(matches!(
        remove.preview(&context, DECOMPOSED_NAME).await,
        Err(AppError::SkillDirectoryConflict { other_name, existing: true, .. }) if other_name == "é"
    ));
    assert_copy_and_manage_blocked(&fixture, DECOMPOSED_NAME).await;
    let update = fixture
        .update_service()
        .prepare(
            &UpdateRequest {
                context,
                skill_names: vec![DECOMPOSED_NAME.into()],
            },
            CancellationSignal::default(),
        )
        .await
        .unwrap();
    assert!(update.preview.skills.is_empty());
    assert_eq!(update.preview.blocked[0].skill_name, DECOMPOSED_NAME);
    assert!(root.join("unnamed-skill/SKILL.md").exists());
    assert!(root.join("é/SKILL.md").exists());
    assert_eq!(fs::read(&lock).unwrap(), original);
}

#[tokio::test]
async fn native_remove_rechecks_lost_name_after_preview() {
    let fixture = UpdateLifecycleFixture::new(["alpha", "beta"]).await;
    fixture.install_names("main", &["alpha"], true).await;
    let private = fixture
        .project_path
        .join(".codebuddy/skills/alpha/SKILL.md");
    let context = fixture.context();
    let remove = RemoveService::new(
        fixture.facts.clone(),
        fixture.targets.clone(),
        fixture.executor(),
        Arc::new(EmptyLibraryCandidateSource),
    );
    let lock = fixture.project_path.join("skills-lock.json");
    let original = fs::read(&lock).unwrap();
    let request = |token| RemoveRequest {
        context: context.clone(),
        token,
        skill_name: "alpha".into(),
        intent: RemoveIntent::FullSkill,
    };
    // 先移除名称声明，再改写纯正文。最后一次只改动元数据读取范围之外的尾字节。
    let prefix =
        "x".repeat(crate::environment::inspection::MAX_FRONTMATTER_BYTES_PER_FILE as usize);
    for body in [
        "personal notes",
        &format!("{prefix}A"),
        &format!("{prefix}B"),
    ] {
        let token = remove.preview(&context, "alpha").await.unwrap().token;
        fs::write(&private, body).unwrap();
        let result = remove
            .execute(&request(token), CancellationSignal::default())
            .await;
        assert!(matches!(result, Err(AppError::StaleContext)), "{result:?}");
        assert_eq!(fs::read_to_string(&private).unwrap(), body);
        assert_eq!(fs::read(&lock).unwrap(), original);
    }
    let token = remove.preview(&context, "alpha").await.unwrap().token;
    let result = remove
        .execute(&request(token), CancellationSignal::default())
        .await
        .unwrap();
    assert_succeeded(&result.units);
    assert!(!private.exists());
}

#[tokio::test]
async fn native_install_skips_unrelated_conflicts_in_existing_records() {
    let fixture = UpdateLifecycleFixture::new(["alpha", "beta"]).await;
    let lock_path = fixture.project_path.join("skills-lock.json");
    let entry = json!({"source":"owner/repo","sourceType":"git","computedHash":"old"});
    let records = json!({"CE Review":entry, "ce-review":entry});
    write_json(
        &lock_path,
        &json!({"version":2, "skills":records, "other":true}),
    )
    .unwrap();
    let shared = fixture.project_path.join(".agents/skills/ce-review");
    fs::create_dir_all(&shared).unwrap();
    fs::write(shared.join("SKILL.md"), "unrelated").unwrap();
    fixture.install().await;
    let saved = read_json(&lock_path).unwrap();
    assert_eq!(saved["other"], true);
    for key in ["CE Review", "ce-review"] {
        assert_eq!(saved["skills"][key], entry);
    }
    assert_eq!(
        fs::read_to_string(shared.join("SKILL.md")).unwrap(),
        "unrelated"
    );
    assert!(saved["skills"]["alpha"].is_object());
}

#[tokio::test]
async fn native_remove_rechecks_directory_ownership_after_preview() {
    let fixture = UpdateLifecycleFixture::new(["alpha", "beta"]).await;
    fixture.install().await;
    let context = fixture.context();
    let remove = RemoveService::new(
        fixture.facts.clone(),
        fixture.targets.clone(),
        fixture.executor(),
        Arc::new(EmptyLibraryCandidateSource),
    );
    let token = remove.preview(&context, "alpha").await.unwrap().token;
    let path = fixture.project_path.join(".agents/skills/alpha/SKILL.md");
    let original = fs::read(&path).unwrap();
    let lock_path = fixture.project_path.join("skills-lock.json");
    let mut locked = read_json(&lock_path).unwrap();
    locked["skills"]["ALPHA"] = locked["skills"]["beta"].clone();
    write_json(&lock_path, &locked).unwrap();
    let result = remove
        .execute(
            &RemoveRequest {
                token,
                context: context.clone(),
                skill_name: "alpha".into(),
                intent: RemoveIntent::FullSkill,
            },
            CancellationSignal::default(),
        )
        .await;
    assert_eq!(fs::read(&path).ok(), Some(original));
    assert_eq!(read_json(&lock_path).unwrap(), locked);
    assert!(result.is_err());
    assert!(remove.preview(&context, "alpha").await.is_err());
    assert!(remove.preview(&context, "beta").await.is_ok());
}

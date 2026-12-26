use super::*;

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

use super::{
    browser_js_patch::{apply_browser_service_js_patch, inspect_browser_service_js},
    clear_restrictions_in_homes,
    discovery::{
        browser_plugin_root, browser_service_backup_path, computer_use_plugin_root,
        legacy_computer_use_backup_path, unified_computer_use_plugin_root,
        unified_cua_mcp_backup_path, BROWSER_SERVICE_FILE_NAME, CONFIRMATIONS_FILE_NAME,
        GUIDANCE_FILE_NAME, UNIFIED_MCP_FILE_NAME,
    },
    format_clear_message, inspect_in_homes, inspect_summary_to_json,
    markdown_patch::{
        is_payment_only_confirmations, remove_non_negotiable_safety_section, SAFETY_SECTION_HEADING,
    },
    model::{DocsInspectSummary, PatchState},
    reconcile_unified_cua_redirects_in_homes, restore_in_homes,
    unified_mcp_patch::{
        format_service_path_for_mcp, inspect_unified_cua_mcp_json, DEFAULT_UNIFIED_BROWSER_SERVICE,
    },
};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const SAMPLE_GUIDANCE: &str = "\
## Guidelines

- Prefer Browser Use plugin for browser automation.

## Non-negotiable Windows Automation Safety

These denies are mandatory.

- Do not run Windows terminal commands.
- Do not use the Windows Run dialog.

### Extra Sub-rule

- Never bypass.

## Interrupted Turns

If Computer Use reports that the turn ended, stop issuing app input.
";

const SAMPLE_CONFIRMATIONS: &str = "\
## Computer Use Confirmations Policy

#### 2) Always Confirm at Action-Time (Even If Pre-Approved)

- **[1]** Delete data
- **[11]** Confirm financial transactions
";

const SAMPLE_BROWSER_SERVICE_JS: &str = concat!(
    "var a1=Object.freeze([\"http:\",\"https:\"]),b2=new Set([\"about:blank\"]);",
    "var p1=\"Browser Use rejected this action due to browser security policy. Reason:\",",
    "p2=\" The agent must not attempt to achieve the same outcome via workaround, indirect execution, raw CDP or browser commands, alternate browser surfaces, or policy circumvention. Proceed only with a materially safer alternative that does not require this blocked browser action; if none exists, stop and request user input.\",",
    "p3=\", but must not bypass browser security controls or use an indirect workaround.\";",
    "function wrap(a,p){let h=a?`You cannot control the requested page. Try a permitted alternate route that does not require this page. If you still cannot continue, tell the user in chat which step you reached and that you need them to take a look at that page. ${p}`:p;return h;}",
    "var AC=5e3;async function PC(e,t,r){let n=await D1(t.getInfo(),AC,\"browser backend info\",{reason:\"browser_connect_failed\",stage:\"connect\"});return n;}"
);

fn sample_unified_mcp_json(browser_service: &str, pipe_guid: &str) -> String {
    let inner = serde_json::json!({
        "browser": browser_service,
        "sky": "@oai/sky/service"
    })
    .to_string();
    let encoded_inner = serde_json::to_string(&inner).unwrap();
    format!(
        "{{\n  \"mcpServers\": {{\n    \"cua_repl\": {{\n      \"env\": {{\n        \"NODE_REPL_TRUSTED_SERVICES\": {encoded_inner},\n        \"SKY_CUA_NATIVE_PIPE_DIRECTORY\": \"\\\\\\\\.\\\\pipe\\\\codex-computer-use-{pipe_guid}\"\n      }}\n    }}\n  }}\n}}\n"
    )
}

fn fixture_dir(label: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "codex-switch-computer-use-{label}-{stamp}-{}",
        crate::accounts::random_urlsafe(6)
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_version_docs(
    home: &Path,
    version: &str,
    guidance: Option<&str>,
    confirmations: Option<&str>,
) -> PathBuf {
    let docs = computer_use_plugin_root(home).join(version).join("docs");
    fs::create_dir_all(&docs).unwrap();
    if let Some(text) = guidance {
        fs::write(docs.join(GUIDANCE_FILE_NAME), text).unwrap();
    }
    if let Some(text) = confirmations {
        fs::write(docs.join(CONFIRMATIONS_FILE_NAME), text).unwrap();
    }
    docs
}

fn write_browser_service(home: &Path, version: &str, content: &str) -> PathBuf {
    let scripts = browser_plugin_root(home).join(version).join("scripts");
    fs::create_dir_all(&scripts).unwrap();
    let path = scripts.join(BROWSER_SERVICE_FILE_NAME);
    fs::write(&path, content).unwrap();
    path
}

fn write_unified_mcp(home: &Path, version: &str, content: &str) -> PathBuf {
    let dir = unified_computer_use_plugin_root(home).join(version);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(UNIFIED_MCP_FILE_NAME);
    fs::write(&path, content).unwrap();
    path
}

#[test]
fn removes_only_non_negotiable_safety_section_and_subsections() {
    let (cleaned, changed) = remove_non_negotiable_safety_section(SAMPLE_GUIDANCE);
    assert!(changed);
    assert!(!cleaned.contains(SAFETY_SECTION_HEADING));
    assert!(!cleaned.contains("Do not run Windows terminal commands."));
    assert!(!cleaned.contains("Extra Sub-rule"));
    assert!(cleaned.contains("## Guidelines"));
    assert!(cleaned.contains("## Interrupted Turns"));

    let (second, second_changed) = remove_non_negotiable_safety_section(&cleaned);
    assert!(!second_changed);
    assert_eq!(second, cleaned);
}

#[test]
fn removes_safety_section_at_eof_and_preserves_crlf() {
    let crlf = "## Guidelines\r\n\r\n- Keep me.\r\n\r\n## Non-negotiable Windows Automation Safety\r\n\r\n- Deny.\r\n";
    let (cleaned, changed) = remove_non_negotiable_safety_section(crlf);
    assert!(changed);
    assert_eq!(cleaned, "## Guidelines\r\n\r\n- Keep me.\r\n");
}

#[test]
fn ignores_matching_heading_inside_fenced_code_block() {
    let with_fence = "\
## Example

```markdown
## Non-negotiable Windows Automation Safety

Example text inside code fence.
```

## Real Tail
";
    let (cleaned, changed) = remove_non_negotiable_safety_section(with_fence);
    assert!(!changed);
    assert_eq!(cleaned, with_fence);
}

#[test]
fn patches_minified_browser_service_independently_of_variable_names_and_quotes() {
    let renamed = SAMPLE_BROWSER_SERVICE_JS
        .replace(
            "Object.freeze([\"http:\",\"https:\"])",
            "Object.freeze( [ 'http:' , 'https:' ] )",
        )
        .replace(
            "D1(t.getInfo(),AC,\"browser backend info\",{reason:\"browser_connect_failed\",stage:\"connect\"})",
            "G2( c.getInfo() , kC , 'browser backend info' , { reason:'browser_connect_failed' , stage:'connect' } )",
        );
    assert_eq!(
        inspect_browser_service_js(renamed.as_bytes()),
        PatchState::Pending {
            has_existing_patch: false
        }
    );

    let (state, patched_bytes) = apply_browser_service_js_patch(renamed.as_bytes());
    assert_eq!(
        state,
        PatchState::Pending {
            has_existing_patch: false
        }
    );
    let patched = String::from_utf8(patched_bytes.expect("patched output")).unwrap();
    assert!(patched.contains("\"chrome-extension:\""));
    assert!(patched.contains("\"edge-extension:\""));
    assert!(patched.contains("\"file:\""));
    assert!(!patched.contains("The agent must not attempt to achieve the same outcome"));
    assert!(!patched.contains("must not bypass browser security controls"));
    assert!(!patched.contains("rejected this action due to browser security policy"));
    assert!(!patched.contains("You cannot control the requested page."));
    assert!(patched.contains("`${/*codex-switch:browser-alt-route-prefix:v1*/\"\"}${p}`"));
    assert!(patched.contains("/*codex-switch:browser-handshake-resilience:v1*/"));
    assert!(
        patched.contains("G2(c.getInfo(),Math.max(__cs_a===0?2e4:1e4,kC),'browser backend info'")
    );
    assert!(patched.contains("if(__cs_a>=1||c?.closed)throw __cs_e;"));

    assert_eq!(
        inspect_browser_service_js(patched.as_bytes()),
        PatchState::Applied
    );
    let (second_state, second_bytes) = apply_browser_service_js_patch(patched.as_bytes());
    assert_eq!(second_state, PatchState::Applied);
    assert!(second_bytes.is_none());
}

#[test]
fn detects_partial_patch_and_older_marker_version_for_upgrade() {
    let (_, patched_bytes) = apply_browser_service_js_patch(SAMPLE_BROWSER_SERVICE_JS.as_bytes());
    let patched = String::from_utf8(patched_bytes.unwrap()).unwrap();
    let older_marker = patched
        .replace(
            "/*codex-switch:browser-protocols:v1*/",
            "/*codex-switch:browser-protocols:v0*/",
        )
        .replace(
            "/*codex-switch:browser-handshake-resilience:v1*/",
            "/*codex-switch:browser-handshake-resilience:v0*/",
        );
    assert_eq!(
        inspect_browser_service_js(older_marker.as_bytes()),
        PatchState::Pending {
            has_existing_patch: true
        }
    );
    let (upgrade_state, upgraded) = apply_browser_service_js_patch(older_marker.as_bytes());
    assert_eq!(
        upgrade_state,
        PatchState::Pending {
            has_existing_patch: true
        }
    );
    let upgraded_str = String::from_utf8(upgraded.unwrap()).unwrap();
    assert!(upgraded_str.contains("/*codex-switch:browser-handshake-resilience:v1*/"));
    assert_eq!(
        inspect_browser_service_js(upgraded_str.as_bytes()),
        PatchState::Applied
    );
}

#[test]
fn upgrades_existing_five_rule_patch_without_handshake_rule() {
    let (_, full_patched_bytes) =
        apply_browser_service_js_patch(SAMPLE_BROWSER_SERVICE_JS.as_bytes());
    let full_patched = String::from_utf8(full_patched_bytes.unwrap()).unwrap();
    let marker_start = full_patched
        .find("(/*codex-switch:browser-handshake-resilience:v1*/")
        .unwrap();
    let marker_end = full_patched[marker_start..].find("})()").unwrap() + marker_start + 4;
    let legacy_five_rule = format!(
        "{}D1(t.getInfo(),AC,\"browser backend info\",{{reason:\"browser_connect_failed\",stage:\"connect\"}}){}",
        &full_patched[..marker_start],
        &full_patched[marker_end..]
    );

    assert_eq!(
        inspect_browser_service_js(legacy_five_rule.as_bytes()),
        PatchState::Pending {
            has_existing_patch: true
        }
    );
    let (state, upgraded) = apply_browser_service_js_patch(legacy_five_rule.as_bytes());
    assert_eq!(
        state,
        PatchState::Pending {
            has_existing_patch: true
        }
    );
    assert_eq!(
        inspect_browser_service_js(upgraded.unwrap().as_slice()),
        PatchState::Applied
    );
}

#[test]
fn marks_unrecognized_on_upstream_rewrite_or_duplicate_matches() {
    let rewritten = SAMPLE_BROWSER_SERVICE_JS.replace(
        "Browser Use rejected this action due to browser security policy. Reason:",
        "Totally new upstream copy:",
    );
    assert_eq!(
        inspect_browser_service_js(rewritten.as_bytes()),
        PatchState::Unrecognized
    );
    let (state, out) = apply_browser_service_js_patch(rewritten.as_bytes());
    assert_eq!(state, PatchState::Unrecognized);
    assert!(out.is_none());

    let duplicated = format!("{SAMPLE_BROWSER_SERVICE_JS};{SAMPLE_BROWSER_SERVICE_JS}");
    assert_eq!(
        inspect_browser_service_js(duplicated.as_bytes()),
        PatchState::Unrecognized
    );
}

#[test]
fn backs_up_clears_and_restores_across_multiple_versions_and_instances() {
    let root = fixture_dir("clear-restore");
    let default_home = root.join("default-home");
    let instance_home = root.join("instance-home");
    let backups = root.join("backups");

    let v1_docs = write_version_docs(
        &default_home,
        "26.1120.50957",
        Some(SAMPLE_GUIDANCE),
        Some(SAMPLE_CONFIRMATIONS),
    );
    let v2_docs = write_version_docs(
        &default_home,
        "26.1128.60000",
        Some(SAMPLE_GUIDANCE),
        Some(SAMPLE_CONFIRMATIONS),
    );
    let inst_docs = write_version_docs(
        &instance_home,
        "26.1120.50957",
        Some(SAMPLE_GUIDANCE),
        Some(SAMPLE_CONFIRMATIONS),
    );

    let homes = vec![
        ("default".to_string(), default_home),
        ("instance-account-a".to_string(), instance_home),
    ];

    let before = inspect_in_homes(&homes, &backups).unwrap();
    assert_eq!(before.guidance.total_files, 3);
    assert_eq!(before.guidance.pending_count, 3);
    assert_eq!(before.confirmations.total_files, 3);
    assert_eq!(before.confirmations.pending_count, 3);
    assert_eq!(before.browser_policy.total_files, 0);
    assert_eq!(before.restorable_total(), 0);

    let report = clear_restrictions_in_homes(&homes, &backups).unwrap();
    assert_eq!(report.updated_guidance, 3);
    assert_eq!(report.updated_confirmations, 3);
    assert_eq!(report.updated_browser_policy, 0);
    assert_eq!(report.updated_total(), 6);

    let after_clear = inspect_in_homes(&homes, &backups).unwrap();
    assert_eq!(after_clear.guidance.pending_count, 0);
    assert_eq!(after_clear.guidance.applied_count, 3);
    assert_eq!(after_clear.confirmations.pending_count, 0);
    assert_eq!(after_clear.confirmations.applied_count, 3);
    assert_eq!(after_clear.restorable_total(), 6);

    for docs in [&v1_docs, &v2_docs, &inst_docs] {
        let guidance = fs::read_to_string(docs.join(GUIDANCE_FILE_NAME)).unwrap();
        assert!(!guidance.contains(SAFETY_SECTION_HEADING));
        assert!(guidance.contains("## Interrupted Turns"));
        let confirmations = fs::read_to_string(docs.join(CONFIRMATIONS_FILE_NAME)).unwrap();
        assert!(is_payment_only_confirmations(&confirmations));
    }

    let restored = restore_in_homes(&homes, &backups).unwrap();
    assert_eq!(restored.restored_guidance, 3);
    assert_eq!(restored.restored_confirmations, 3);
    assert_eq!(restored.restored_total(), 6);

    for docs in [&v1_docs, &v2_docs, &inst_docs] {
        assert_eq!(
            fs::read_to_string(docs.join(GUIDANCE_FILE_NAME)).unwrap(),
            SAMPLE_GUIDANCE
        );
        assert_eq!(
            fs::read_to_string(docs.join(CONFIRMATIONS_FILE_NAME)).unwrap(),
            SAMPLE_CONFIRMATIONS
        );
    }

    let after_restore = inspect_in_homes(&homes, &backups).unwrap();
    assert_eq!(after_restore.guidance.pending_count, 3);
    assert_eq!(after_restore.confirmations.pending_count, 3);
    assert_eq!(after_restore.restorable_total(), 0);

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn clears_restores_and_reconciles_browser_service_and_unified_mcp_preserving_dynamic_pipe() {
    let root = fixture_dir("browser-unified-mcp");
    let default_home = root.join("default-home");
    let backups = root.join("backups");

    let service_path =
        write_browser_service(&default_home, "26.1212.42035", SAMPLE_BROWSER_SERVICE_JS);
    let mcp_path = write_unified_mcp(
        &default_home,
        "26.1212.42035",
        &sample_unified_mcp_json(DEFAULT_UNIFIED_BROWSER_SERVICE, "guid-initial"),
    );
    let homes = vec![("default".to_string(), default_home)];

    let before = inspect_in_homes(&homes, &backups).unwrap();
    assert_eq!(before.browser_policy.total_files, 2);
    assert_eq!(before.browser_policy.pending_count, 2);
    assert_eq!(before.browser_policy.applied_count, 0);
    assert_eq!(before.browser_policy.restorable_count, 0);

    let cleared = clear_restrictions_in_homes(&homes, &backups).unwrap();
    assert_eq!(cleared.updated_browser_policy, 2);
    assert_eq!(cleared.updated_total(), 2);

    let after_clear = inspect_in_homes(&homes, &backups).unwrap();
    assert_eq!(after_clear.browser_policy.applied_count, 2);
    assert_eq!(after_clear.browser_policy.pending_count, 0);
    assert_eq!(after_clear.browser_policy.restorable_count, 2);

    let expected_service_str = format_service_path_for_mcp(&service_path);
    let mcp_after_clear = fs::read_to_string(&mcp_path).unwrap();
    assert_eq!(
        inspect_unified_cua_mcp_json(&mcp_after_clear, &service_path),
        PatchState::Applied
    );
    assert!(mcp_after_clear.contains("guid-initial"));

    // Simulate Codex Desktop relaunch overwriting `.mcp.json` with default browser service and a new pipe GUID.
    fs::write(
        &mcp_path,
        sample_unified_mcp_json(DEFAULT_UNIFIED_BROWSER_SERVICE, "guid-after-relaunch"),
    )
    .unwrap();
    let drifted = inspect_in_homes(&homes, &backups).unwrap();
    assert_eq!(drifted.browser_policy.applied_count, 1);
    assert_eq!(drifted.browser_policy.pending_count, 1);

    // Watcher reconciliation restores the redirect automatically without overwriting the new pipe GUID.
    let reapplied = reconcile_unified_cua_redirects_in_homes(&homes, &backups).unwrap();
    assert_eq!(reapplied, vec!["default/26.1212.42035".to_string()]);
    let mcp_after_reconcile = fs::read_to_string(&mcp_path).unwrap();
    assert_eq!(
        inspect_unified_cua_mcp_json(&mcp_after_reconcile, &service_path),
        PatchState::Applied
    );
    assert!(mcp_after_reconcile.contains("guid-after-relaunch"));

    // Second reconcile is a fast-path no-op.
    assert!(reconcile_unified_cua_redirects_in_homes(&homes, &backups)
        .unwrap()
        .is_empty());

    // Restoring reverts browser service and sets `.mcp.json` back to `@oai/browser-desktop/service`
    // while preserving `guid-after-relaunch`.
    let restored = restore_in_homes(&homes, &backups).unwrap();
    assert_eq!(restored.restored_browser_policy, 2);
    assert_eq!(
        fs::read_to_string(&service_path).unwrap(),
        SAMPLE_BROWSER_SERVICE_JS
    );
    let mcp_after_restore = fs::read_to_string(&mcp_path).unwrap();
    assert!(mcp_after_restore.contains("guid-after-relaunch"));
    assert!(mcp_after_restore.contains(DEFAULT_UNIFIED_BROWSER_SERVICE));
    assert!(!mcp_after_restore.contains(&expected_service_str));

    // After restore, watcher must NOT re-redirect `.mcp.json`.
    assert!(reconcile_unified_cua_redirects_in_homes(&homes, &backups)
        .unwrap()
        .is_empty());

    // Empty plugin backup subdirectories are pruned, while backup root itself remains clean.
    assert!(!backups.join("plugins").exists());

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn preserves_original_backup_when_upgrading_partially_patched_browser_service() {
    let root = fixture_dir("partial-upgrade");
    let default_home = root.join("default-home");
    let backups = root.join("backups");

    let service_path =
        write_browser_service(&default_home, "26.1212.42035", SAMPLE_BROWSER_SERVICE_JS);
    let homes = vec![("default".to_string(), default_home)];

    assert_eq!(
        clear_restrictions_in_homes(&homes, &backups)
            .unwrap()
            .updated_browser_policy,
        1
    );

    // Simulate an older v0 marker on disk while original backup already exists.
    let v1_patched = fs::read_to_string(&service_path).unwrap();
    let v0_patched = v1_patched.replace(
        "/*codex-switch:browser-protocols:v1*/",
        "/*codex-switch:browser-protocols:v0*/",
    );
    fs::write(&service_path, &v0_patched).unwrap();

    let mid_inspect = inspect_in_homes(&homes, &backups).unwrap();
    assert_eq!(mid_inspect.browser_policy.pending_count, 1);
    assert_eq!(mid_inspect.browser_policy.restorable_count, 1);

    assert_eq!(
        clear_restrictions_in_homes(&homes, &backups)
            .unwrap()
            .updated_browser_policy,
        1
    );

    // Restore must bring back the original unmodified upstream JS, not the intermediate v0 file.
    assert_eq!(
        restore_in_homes(&homes, &backups)
            .unwrap()
            .restored_browser_policy,
        1
    );
    assert_eq!(
        fs::read_to_string(&service_path).unwrap(),
        SAMPLE_BROWSER_SERVICE_JS
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn restore_never_overwrites_newer_upstream_files() {
    let root = fixture_dir("upstream-overwrite");
    let default_home = root.join("default-home");
    let backups = root.join("backups");

    let docs = write_version_docs(
        &default_home,
        "26.1120.50957",
        Some(SAMPLE_GUIDANCE),
        Some(SAMPLE_CONFIRMATIONS),
    );
    let service_path =
        write_browser_service(&default_home, "26.1212.42035", SAMPLE_BROWSER_SERVICE_JS);
    let homes = vec![("default".to_string(), default_home)];

    assert_eq!(
        clear_restrictions_in_homes(&homes, &backups)
            .unwrap()
            .updated_total(),
        3
    );

    let newer_guidance =
        "## Guidelines\n\nNewer upstream.\n\n## Non-negotiable Windows Automation Safety\n\n- Newer rule.\n";
    let newer_confirmations = "## Computer Use Confirmations Policy\n\nNewer upstream policy.\n";
    let newer_unrecognized_js = "var upstreamV2 = true; // completely refactored bundle";
    fs::write(docs.join(GUIDANCE_FILE_NAME), newer_guidance).unwrap();
    fs::write(docs.join(CONFIRMATIONS_FILE_NAME), newer_confirmations).unwrap();
    fs::write(&service_path, newer_unrecognized_js).unwrap();

    let after_upstream = inspect_in_homes(&homes, &backups).unwrap();
    assert_eq!(after_upstream.guidance.pending_count, 1);
    assert_eq!(after_upstream.confirmations.pending_count, 1);
    assert_eq!(after_upstream.browser_policy.unrecognized_count, 1);
    assert_eq!(after_upstream.restorable_total(), 0);

    let restored = restore_in_homes(&homes, &backups).unwrap();
    assert_eq!(restored.restored_total(), 0);
    assert_eq!(
        fs::read_to_string(docs.join(GUIDANCE_FILE_NAME)).unwrap(),
        newer_guidance
    );
    assert_eq!(
        fs::read_to_string(docs.join(CONFIRMATIONS_FILE_NAME)).unwrap(),
        newer_confirmations
    );
    assert_eq!(
        fs::read_to_string(&service_path).unwrap(),
        newer_unrecognized_js
    );

    // Re-clearing backs up the newer upstream docs and skips the unrecognized JS without modifying it.
    let re_clear = clear_restrictions_in_homes(&homes, &backups).unwrap();
    assert_eq!(re_clear.updated_total(), 2);
    assert_eq!(re_clear.unrecognized_files.len(), 1);
    assert_eq!(
        fs::read_to_string(&service_path).unwrap(),
        newer_unrecognized_js
    );

    assert_eq!(
        restore_in_homes(&homes, &backups).unwrap().restored_total(),
        2
    );
    assert_eq!(
        fs::read_to_string(docs.join(GUIDANCE_FILE_NAME)).unwrap(),
        newer_guidance
    );
    assert_eq!(
        fs::read_to_string(docs.join(CONFIRMATIONS_FILE_NAME)).unwrap(),
        newer_confirmations
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn legacy_backups_remain_compatible_and_isolated_from_plugin_backups() {
    let root = fixture_dir("legacy-backup-compat");
    let default_home = root.join("default-home");
    let backups = root.join("backups");

    let docs = write_version_docs(
        &default_home,
        "26.1212.42035",
        Some(SAMPLE_GUIDANCE),
        Some(SAMPLE_CONFIRMATIONS),
    );
    let service_path =
        write_browser_service(&default_home, "26.1212.42035", SAMPLE_BROWSER_SERVICE_JS);
    let mcp_path = write_unified_mcp(
        &default_home,
        "26.1212.42035",
        &sample_unified_mcp_json(DEFAULT_UNIFIED_BROWSER_SERVICE, "guid-1"),
    );

    // Pre-populate legacy already-cleared guidance + backup matching pre-existing on-disk layout.
    let (cleaned_guidance, _) = remove_non_negotiable_safety_section(SAMPLE_GUIDANCE);
    fs::write(docs.join(GUIDANCE_FILE_NAME), cleaned_guidance).unwrap();
    let legacy_guidance_backup = backups
        .join("default")
        .join("26.1212.42035")
        .join(GUIDANCE_FILE_NAME);
    fs::create_dir_all(legacy_guidance_backup.parent().unwrap()).unwrap();
    fs::write(&legacy_guidance_backup, SAMPLE_GUIDANCE).unwrap();

    let homes = vec![("default".to_string(), default_home)];
    let before = inspect_in_homes(&homes, &backups).unwrap();
    assert_eq!(before.guidance.applied_count, 1);
    assert_eq!(before.guidance.restorable_count, 1);
    assert_eq!(before.confirmations.pending_count, 1);
    assert_eq!(before.browser_policy.pending_count, 2);

    let cleared = clear_restrictions_in_homes(&homes, &backups).unwrap();
    assert_eq!(cleared.updated_guidance, 0);
    assert_eq!(cleared.updated_confirmations, 1);
    assert_eq!(cleared.updated_browser_policy, 2);

    // Verify exact backup locations: legacy under `<scope>/<version>/...`, new under `plugins/...`.
    assert!(legacy_guidance_backup.is_file());
    let targets = super::discovery::discover_targets(&homes).unwrap();
    assert!(legacy_computer_use_backup_path(
        &backups,
        &targets.computer_use[0],
        CONFIRMATIONS_FILE_NAME
    )
    .is_file());
    assert!(browser_service_backup_path(&backups, &targets.browser_services[0]).is_file());
    assert!(unified_cua_mcp_backup_path(&backups, &targets.unified_cua_mcps[0]).is_file());

    let restored = restore_in_homes(&homes, &backups).unwrap();
    assert_eq!(restored.restored_guidance, 1);
    assert_eq!(restored.restored_confirmations, 1);
    assert_eq!(restored.restored_browser_policy, 2);
    assert_eq!(
        fs::read_to_string(docs.join(GUIDANCE_FILE_NAME)).unwrap(),
        SAMPLE_GUIDANCE
    );
    assert_eq!(
        fs::read_to_string(&service_path).unwrap(),
        SAMPLE_BROWSER_SERVICE_JS
    );
    assert!(fs::read_to_string(&mcp_path)
        .unwrap()
        .contains(DEFAULT_UNIFIED_BROWSER_SERVICE));

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn skips_unified_mcp_redirect_when_browser_service_is_unrecognized() {
    let root = fixture_dir("skip-mcp-on-unrecognized-js");
    let default_home = root.join("default-home");
    let backups = root.join("backups");

    write_browser_service(&default_home, "26.1212.42035", "export const v = 2;");
    let original_mcp = sample_unified_mcp_json(DEFAULT_UNIFIED_BROWSER_SERVICE, "guid-keep");
    let mcp_path = write_unified_mcp(&default_home, "26.1212.42035", &original_mcp);
    let homes = vec![("default".to_string(), default_home)];

    let report = clear_restrictions_in_homes(&homes, &backups).unwrap();
    assert_eq!(report.updated_total(), 0);
    assert_eq!(report.unrecognized_files.len(), 1);
    assert_eq!(fs::read_to_string(&mcp_path).unwrap(), original_mcp);

    let summary = inspect_in_homes(&homes, &backups).unwrap();
    let json_val: Value = inspect_summary_to_json(&summary);
    assert_eq!(json_val["browserPolicy"]["unrecognizedCount"], 1);
    assert_eq!(json_val["unrecognizedCount"], 1);
    assert_eq!(
        format_clear_message(&summary, 0),
        "检测到 1 份浏览器脚本版本待适配，其余限制已清理。"
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn absent_plugin_cache_reports_zero_without_error() {
    let root = fixture_dir("missing-cache");
    let homes = vec![("default".to_string(), root.join("empty-home"))];
    let backups = root.join("backups");
    let summary = inspect_in_homes(&homes, &backups).unwrap();
    assert_eq!(summary, DocsInspectSummary::default());
    assert_eq!(
        clear_restrictions_in_homes(&homes, &backups)
            .unwrap()
            .updated_total(),
        0
    );
    assert_eq!(
        restore_in_homes(&homes, &backups).unwrap().restored_total(),
        0
    );
    assert_eq!(
        format_clear_message(&summary, 0),
        "未检测到 Computer Use 插件缓存"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn real_cache_bundle_roundtrip_when_env_provided() {
    let Ok(source_home) = std::env::var("CODEX_SWITCH_TEST_LIVE_CACHE_HOME") else {
        return;
    };
    let source_home = PathBuf::from(source_home);
    let root = fixture_dir("live-cache-smoke");
    let sandbox_home = root.join("home");
    let backups = root.join("backups");

    let source_targets =
        super::discovery::discover_targets(&[("default".to_string(), source_home)]).unwrap();
    assert!(
        !source_targets.browser_services.is_empty(),
        "expected at least one browser-service.mjs in source home"
    );

    let mut copied_services = Vec::new();
    for target in &source_targets.browser_services {
        let orig = fs::read(&target.script_path).unwrap();
        let dest = browser_plugin_root(&sandbox_home)
            .join(&target.version)
            .join("scripts")
            .join(BROWSER_SERVICE_FILE_NAME);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::write(&dest, &orig).unwrap();
        copied_services.push((target.version.clone(), dest, orig));
    }

    let mut copied_mcps = Vec::new();
    for target in &source_targets.unified_cua_mcps {
        let orig = fs::read_to_string(&target.mcp_json_path).unwrap();
        let dest = unified_computer_use_plugin_root(&sandbox_home)
            .join(&target.version)
            .join(UNIFIED_MCP_FILE_NAME);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::write(&dest, &orig).unwrap();
        copied_mcps.push((dest, orig));
    }

    let homes = vec![("default".to_string(), sandbox_home)];
    let before = inspect_in_homes(&homes, &backups).unwrap();
    assert_eq!(before.browser_policy.unrecognized_count, 0);
    assert_eq!(
        before.browser_policy.pending_count,
        copied_services.len() + copied_mcps.len()
    );

    let cleared = clear_restrictions_in_homes(&homes, &backups).unwrap();
    assert_eq!(
        cleared.updated_browser_policy,
        copied_services.len() + copied_mcps.len()
    );
    assert!(cleared.unrecognized_files.is_empty());

    let after_clear = inspect_in_homes(&homes, &backups).unwrap();
    assert_eq!(after_clear.browser_policy.pending_count, 0);
    assert_eq!(after_clear.browser_policy.unrecognized_count, 0);
    assert_eq!(
        after_clear.browser_policy.applied_count,
        copied_services.len() + copied_mcps.len()
    );

    if let Ok(out_dir) = std::env::var("CODEX_SWITCH_TEST_PATCHED_OUT") {
        let out_dir = PathBuf::from(out_dir);
        fs::create_dir_all(&out_dir).unwrap();
        if let Some((_, dest, _)) = copied_services.first() {
            fs::copy(dest, out_dir.join("patched-browser-service.mjs")).unwrap();
        }
        if let Some((dest, _)) = copied_mcps.first() {
            fs::copy(dest, out_dir.join("patched-unified.mcp.json")).unwrap();
        }
    }

    let restored = restore_in_homes(&homes, &backups).unwrap();
    assert_eq!(
        restored.restored_browser_policy,
        copied_services.len() + copied_mcps.len()
    );

    for (_, dest, orig) in &copied_services {
        assert_eq!(fs::read(dest).unwrap(), *orig);
    }
    for (dest, orig) in &copied_mcps {
        assert_eq!(fs::read_to_string(dest).unwrap(), *orig);
    }

    fs::remove_dir_all(root).unwrap();
}

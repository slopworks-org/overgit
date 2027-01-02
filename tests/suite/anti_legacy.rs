#[cfg(test)]
mod tests {
    use crate::support::{OutputExt as _, Pair, Sandbox, assert_file, cli_code, row};
    use serde_json::{Value, json};
    use std::{
        collections::BTreeMap,
        fs,
        os::unix::process::ExitStatusExt as _,
        path::{Path, PathBuf},
    };

    fn collect_rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
        let mut entries: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                collect_rust_files(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }

    fn src_files() -> Vec<(String, String)> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut paths = Vec::new();
        collect_rust_files(&root.join("src"), &mut paths);
        paths
            .into_iter()
            .map(|path| {
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_owned();
                let content = fs::read_to_string(&path).unwrap();
                (rel, content)
            })
            .collect()
    }

    fn contains_ident(haystack: &str, ident: &str) -> bool {
        let bytes = haystack.as_bytes();
        let needle = ident.as_bytes();
        let mut start = 0;
        while let Some(offset) = haystack[start..].find(ident) {
            let pos = start + offset;
            let before_ok = pos == 0 || !is_ident_byte(bytes[pos - 1]);
            let after = pos + needle.len();
            let after_ok = after == bytes.len() || !is_ident_byte(bytes[after]);
            if before_ok && after_ok {
                return true;
            }
            start = pos + 1;
        }
        false
    }

    const fn is_ident_byte(b: u8) -> bool {
        b.is_ascii_alphanumeric() || b == b'_'
    }

    fn extract_fn_name(line: &str) -> Option<&str> {
        let trimmed = line.trim_start();
        let rest = if let Some(rest) = trimmed.strip_prefix("fn ") {
            rest
        } else if let Some(idx) = trimmed.find(" fn ") {
            let prefix = &trimmed[..idx];
            if prefix.starts_with("//") {
                return None;
            }
            &trimmed[idx + 4..]
        } else {
            return None;
        };
        let name = rest.split(['(', '<', ' ']).next()?;
        (!name.is_empty() && name.bytes().all(is_ident_byte)).then_some(name)
    }

    fn parse_struct_name(line: &str) -> Option<&str> {
        let trimmed = line.trim_start();
        let rest = if let Some(rest) = trimmed.strip_prefix("struct ") {
            rest
        } else if let Some(idx) = trimmed.find(" struct ") {
            let prefix = &trimmed[..idx];
            if prefix.starts_with("//") {
                return None;
            }
            &trimmed[idx + 8..]
        } else {
            return None;
        };
        let name = rest.split(['{', '(', '<', ';', ' ']).next()?;
        (!name.is_empty() && name.bytes().all(is_ident_byte)).then_some(name)
    }

    fn count_bracket_delta(line: &str) -> i32 {
        let mut delta = 0;
        for byte in line.bytes() {
            match byte {
                b'[' => delta += 1,
                b']' => delta -= 1,
                _ => {}
            }
        }
        delta
    }

    fn count_code_braces(line: &str) -> (bool, i32) {
        let bytes = line.as_bytes();
        let mut i = 0;
        let mut saw_open = false;
        let mut delta = 0;
        let mut in_string = false;
        while i < bytes.len() {
            if in_string {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    in_string = false;
                }
                i += 1;
                continue;
            }
            if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
                break;
            }
            match bytes[i] {
                b'"' => in_string = true,
                b'\'' => {
                    // Skip char literals like `'{'` or `'\''` without confusing lifetimes.
                    if i + 2 < bytes.len() && bytes[i + 2] == b'\'' {
                        i += 3;
                        continue;
                    }
                    if i + 3 < bytes.len() && bytes[i + 1] == b'\\' && bytes[i + 3] == b'\'' {
                        i += 4;
                        continue;
                    }
                }
                b'{' => {
                    saw_open = true;
                    delta += 1;
                }
                b'}' => delta -= 1,
                _ => {}
            }
            i += 1;
        }
        (saw_open, delta)
    }

    #[test]
    fn serde_default_is_only_used_on_compact_manifest_fields() {
        let mut model_fields = Vec::new();
        let mut violations = Vec::new();
        let mut compat_attr_violations = Vec::new();

        for (rel, content) in src_files() {
            let lines: Vec<&str> = content.lines().collect();
            let mut i = 0;
            while i < lines.len() {
                let trimmed = lines[i].trim_start();
                if trimmed.starts_with("#[serde(") {
                    let start = i;
                    let mut attr = String::from(trimmed);
                    let mut depth = count_bracket_delta(trimmed);
                    while depth > 0 && i + 1 < lines.len() {
                        i += 1;
                        attr.push(' ');
                        attr.push_str(lines[i].trim());
                        depth += count_bracket_delta(lines[i]);
                    }
                    for forbidden in ["alias", "other"] {
                        if contains_ident(&attr, forbidden) {
                            compat_attr_violations.push(format!(
                                "{rel}:{}: forbidden #[serde({forbidden})]: {attr}",
                                start + 1
                            ));
                        }
                    }
                    if contains_ident(&attr, "default") {
                        let mut next = i + 1;
                        while next < lines.len()
                            && (lines[next].trim().is_empty()
                                || lines[next].trim_start().starts_with("//")
                                || lines[next].trim_start().starts_with("#["))
                        {
                            next += 1;
                        }
                        let field_line = lines.get(next).map_or("", |line| line.trim());
                        if rel == "src/model.rs" {
                            model_fields.push((start + 1, field_line.to_owned()));
                        } else {
                            violations.push(format!("{rel}:{}: {attr}", start + 1));
                        }
                    }
                }
                i += 1;
            }
        }

        assert!(
            compat_attr_violations.is_empty(),
            "forbidden serde compatibility attributes:\n{}",
            compat_attr_violations.join("\n")
        );
        assert!(
            violations.is_empty(),
            "forbidden #[serde(default)] outside compact Manifest fields:\n{}",
            violations.join("\n")
        );
        assert_eq!(
            model_fields.len(),
            2,
            "expected exactly 2 #[serde(default)] attributes in src/model.rs, found: {model_fields:?}"
        );
        assert!(
            model_fields[0].1.starts_with("pub opaque:"),
            "unexpected field: {:?}",
            model_fields[0]
        );
        assert!(
            model_fields[1].1.starts_with("pub patterns:"),
            "unexpected field: {:?}",
            model_fields[1]
        );
    }

    #[test]
    fn every_overgit_deserialize_struct_denies_unknown_fields() {
        let mut checked = Vec::new();
        let mut missing = Vec::new();

        for (rel, content) in src_files() {
            let lines: Vec<&str> = content.lines().collect();
            let mut attrs: Vec<String> = Vec::new();
            let mut i = 0;
            while i < lines.len() {
                let trimmed = lines[i].trim();
                if trimmed.starts_with("#[") {
                    let mut attr = String::from(trimmed);
                    let mut depth = count_bracket_delta(trimmed);
                    while depth > 0 && i + 1 < lines.len() {
                        i += 1;
                        attr.push(' ');
                        attr.push_str(lines[i].trim());
                        depth += count_bracket_delta(lines[i]);
                    }
                    attrs.push(attr);
                } else if trimmed.is_empty() || trimmed.starts_with("//") {
                    // Keep accumulating attributes separated by comments or blank lines.
                } else {
                    if let Some(name) = parse_struct_name(trimmed) {
                        let derives_deserialize = attrs.iter().any(|attr| {
                            attr.starts_with("#[derive(") && contains_ident(attr, "Deserialize")
                        });
                        if derives_deserialize {
                            checked.push(format!("{rel}::{name}"));
                            let denies_unknown = attrs.iter().any(|attr| {
                                attr.starts_with("#[serde(")
                                    && contains_ident(attr, "deny_unknown_fields")
                            });
                            if !denies_unknown {
                                missing.push(format!("{rel}:{}: struct {name}", i + 1));
                            }
                        }
                    }
                    attrs.clear();
                }
                i += 1;
            }
        }

        assert!(
            checked.len() >= 10,
            "expected to inspect at least 10 Deserialize structs, found: {checked:?}"
        );
        assert!(
            missing.is_empty(),
            "Deserialize structs missing #[serde(deny_unknown_fields)]:\n{}",
            missing.join("\n")
        );
    }

    #[test]
    fn cli_defines_zero_aliases_and_src_has_no_deprecated_items() {
        let files = src_files();
        let main_rs = files
            .iter()
            .find(|(rel, _)| rel == "src/main.rs")
            .map(|(_, content)| content.as_str())
            .unwrap();

        for forbidden in [
            "visible_alias",
            "visible_aliases",
            "alias =",
            "aliases =",
            "short_alias =",
            "short_aliases =",
            "visible_short_alias",
            "visible_short_aliases",
        ] {
            assert!(
                !main_rs.contains(forbidden),
                "src/main.rs must not contain {forbidden:?}"
            );
        }

        let mut deprecated = Vec::new();
        for (rel, content) in &files {
            for (idx, line) in content.lines().enumerate() {
                if line.contains("#[deprecated") {
                    deprecated.push(format!("{rel}:{}: {}", idx + 1, line.trim()));
                }
            }
        }
        assert!(
            deprecated.is_empty(),
            "forbidden #[deprecated] attributes in src/:\n{}",
            deprecated.join("\n")
        );
    }

    #[test]
    fn src_has_zero_legacy_terminology_or_unallowlisted_dot_git_references() {
        let forbidden_terms = [
            "legacy",
            "for compatibility",
            "backward-compat",
            "backward compat",
            "backwards-compat",
            "backwards compat",
            "pre-migration",
        ];
        let mut term_violations = Vec::new();
        let mut dot_git_counts: BTreeMap<(String, String), usize> = BTreeMap::new();

        for (rel, content) in src_files() {
            let mut current_fn: Option<String> = None;
            let mut in_fn_body = false;
            let mut fn_brace_depth = 0i32;
            for (idx, line) in content.lines().enumerate() {
                if current_fn.is_none()
                    && let Some(name) = extract_fn_name(line)
                {
                    current_fn = Some(name.to_owned());
                    in_fn_body = false;
                    fn_brace_depth = 0;
                }
                let exempt_terms =
                    rel == "src/main.rs" && current_fn.as_deref() == Some("check_command_surface");
                if !exempt_terms {
                    let lower = line.to_ascii_lowercase();
                    for term in forbidden_terms {
                        if lower.contains(term) {
                            term_violations.push(format!(
                                "{rel}:{}: contains {term:?}: {}",
                                idx + 1,
                                line.trim()
                            ));
                        }
                    }
                }
                if line.contains(".overgit/.git") {
                    let owner = current_fn.as_deref().unwrap_or("<module>").to_owned();
                    *dot_git_counts.entry((rel.clone(), owner)).or_default() += 1;
                }
                if current_fn.is_some() {
                    let (saw_open, delta) = count_code_braces(line);
                    if saw_open {
                        in_fn_body = true;
                    }
                    fn_brace_depth += delta;
                    if (in_fn_body && fn_brace_depth <= 0)
                        || (!in_fn_body && line.trim_end().ends_with(';'))
                    {
                        current_fn = None;
                        in_fn_body = false;
                        fn_brace_depth = 0;
                    }
                }
            }
        }

        assert!(
            term_violations.is_empty(),
            "forbidden compatibility/legacy terminology in src/:\n{}",
            term_violations.join("\n")
        );

        let expected_dot_git = BTreeMap::from([
            (
                (
                    "src/bootstrap.rs".to_owned(),
                    "relocate_worktree_gitfile".to_owned(),
                ),
                1,
            ),
            (
                (
                    "src/repo.rs".to_owned(),
                    "is_broken_external_worktree".to_owned(),
                ),
                1,
            ),
        ]);
        assert_eq!(
            dot_git_counts, expected_dot_git,
            "unexpected .overgit/.git references in src/"
        );
    }

    #[test]
    fn manifest_rejects_wrong_version_and_unknown_fields() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        sandbox.commit_file("f", b"mine\n", "own");

        let valid_bytes = sandbox.read(".overgit/manifest.json");
        let valid: Value = serde_json::from_slice(&valid_bytes).unwrap();
        let head_before = sandbox.overlay("rev-parse HEAD");
        let index_before = sandbox.overlay("ls-files --stage -z");

        let cases = [
            ("version 1", {
                let mut m = valid.clone();
                m["version"] = json!(1);
                m
            }),
            ("version 3", {
                let mut m = valid.clone();
                m["version"] = json!(3);
                m
            }),
            ("missing version", {
                let mut m = valid.clone();
                m.as_object_mut().unwrap().remove("version");
                m
            }),
            ("unknown top-level field", {
                let mut m = valid.clone();
                m["unexpected"] = json!(true);
                m
            }),
            ("unknown entry field", {
                let mut m = valid.clone();
                m["entries"]["f"]["unexpected"] = json!("nope");
                m
            }),
        ];

        for (label, invalid) in cases {
            let raw = serde_json::to_vec(&invalid).unwrap();
            sandbox.write(".overgit/manifest.json", &raw);
            for cmd in ["list", "attach", "sync"] {
                sandbox.cli(cmd, 1);
                sandbox.assert_file("f", b"mine\n");
                assert_eq!(sandbox.overlay("rev-parse HEAD"), head_before, "{label}");
                assert_eq!(
                    sandbox.overlay("ls-files --stage -z"),
                    index_before,
                    "{label}"
                );
            }
            let report = sandbox.cli("doctor --porcelain", 4).json();
            assert!(
                row(&report, &json!({"code": "manifest-invalid"})).is_some(),
                "{label}: {report}"
            );
        }

        sandbox.write(".overgit/manifest.json", &valid_bytes);
        sandbox.run("doctor");
        assert_eq!(sandbox.run("list --porcelain").stdout, b"override\tf\0");
    }

    #[test]
    fn mutation_journal_rejects_malformed_schemas_and_recovers_valid_journal() {
        let sandbox = Sandbox::new(&[]).initialized();
        sandbox.write("p", b"original bytes\n");
        let killed = sandbox
            .wrapped_cli(
                r#"
case " $* " in *" update-index --add --cacheinfo "*)
    "$REAL_GIT" "$@" || exit $?
    kill -KILL "$PPID"; exit 0 ;;
esac"#,
            )
            .args(["add", "p"])
            .output()
            .unwrap();
        assert_eq!(killed.status.signal(), Some(9));

        let journal_path = sandbox.root.join(".overgit/local/mutation.json");
        let valid_bytes = fs::read(&journal_path).unwrap();
        let valid: Value = serde_json::from_slice(&valid_bytes).unwrap();
        assert_eq!(valid["version"], 1);
        assert!(valid["head_ref"].is_string());
        assert!(valid["directories"].is_object());

        let cases = [
            ("missing head_ref", {
                let mut j = valid.clone();
                j.as_object_mut().unwrap().remove("head_ref");
                j
            }),
            ("missing directories", {
                let mut j = valid.clone();
                j.as_object_mut().unwrap().remove("directories");
                j
            }),
            ("missing version", {
                let mut j = valid.clone();
                j.as_object_mut().unwrap().remove("version");
                j
            }),
            ("wrong version", {
                let mut j = valid.clone();
                j["version"] = json!(2);
                j
            }),
            ("unknown field", {
                let mut j = valid.clone();
                j["unexpected"] = json!(true);
                j
            }),
        ];

        for (label, invalid) in cases {
            let raw = serde_json::to_vec(&invalid).unwrap();
            fs::write(&journal_path, &raw).unwrap();
            sandbox.cli("doctor --fix", 1);
            sandbox.assert_file("p", b"original bytes\n");
            assert_eq!(fs::read(&journal_path).unwrap(), raw, "{label}");
        }

        fs::write(&journal_path, &valid_bytes).unwrap();
        sandbox.run("doctor --fix");
        assert!(!journal_path.exists());
        sandbox.assert_file("p", b"original bytes\n");
    }

    #[test]
    fn sync_journal_rejects_malformed_schemas_and_aborts_valid_journal() {
        let sandbox = Sandbox::new(&[("f", b"fork\n")]).initialized();
        sandbox.commit_file("f", b"ours\n", "own");
        sandbox.upstream(&[("f", Some(b"theirs\n"))]);
        sandbox.cli("sync", 3);

        let sync_path = sandbox.root.join(".overgit/local/sync.json");
        let valid_bytes = fs::read(&sync_path).unwrap();
        let valid: Value = serde_json::from_slice(&valid_bytes).unwrap();
        assert_eq!(valid["version"], 2);
        assert!(valid["checkout"].is_object());
        assert!(valid["unapplied"].is_boolean());
        assert!(valid["directories"].is_object());

        let conflicted_work = sandbox.read("f");
        let cases = [
            ("missing checkout", {
                let mut s = valid.clone();
                s.as_object_mut().unwrap().remove("checkout");
                s
            }),
            ("missing unapplied", {
                let mut s = valid.clone();
                s.as_object_mut().unwrap().remove("unapplied");
                s
            }),
            ("missing directories", {
                let mut s = valid.clone();
                s.as_object_mut().unwrap().remove("directories");
                s
            }),
            ("missing version", {
                let mut s = valid.clone();
                s.as_object_mut().unwrap().remove("version");
                s
            }),
            ("wrong version", {
                let mut s = valid.clone();
                s["version"] = json!(1);
                s
            }),
            ("unknown top-level field", {
                let mut s = valid.clone();
                s["unexpected"] = json!(true);
                s
            }),
            ("unknown checkout field", {
                let mut s = valid.clone();
                s["checkout"]["unexpected"] = json!(true);
                s
            }),
            ("wrong version with completed false", {
                let mut s = valid.clone();
                s["version"] = json!(3);
                s["completed"] = json!(false);
                s
            }),
        ];

        for (label, invalid) in cases {
            let raw = serde_json::to_vec(&invalid).unwrap();
            fs::write(&sync_path, &raw).unwrap();
            for cmd in ["sync --abort", "resolve --keep f"] {
                sandbox.cli(cmd, 1);
                assert_eq!(sandbox.read("f"), conflicted_work, "{label} {cmd}");
                assert_eq!(fs::read(&sync_path).unwrap(), raw, "{label} {cmd}");
            }
            let report = sandbox.cli("doctor --porcelain", 4).json();
            assert!(
                row(&report, &json!({"code": "sync-state-invalid"})).is_some(),
                "{label}: {report}"
            );
            assert!(
                row(&report, &json!({"code": "sync-interrupted"})).is_none(),
                "{label}: {report}"
            );
        }

        fs::write(&sync_path, &valid_bytes).unwrap();
        sandbox.run("sync --abort");
        assert!(!sync_path.exists());
        sandbox.assert_file("f", b"ours\n");
    }

    fn start_conflicted_pull() -> (Pair, PathBuf, PathBuf, Vec<u8>, Value, Vec<u8>) {
        let pair = Pair::new();
        Pair::commit(&pair.source, b"upstream overlay\n", "upstream");
        Pair::commit(&pair.destination, b"local overlay\n", "local");
        cli_code(&pair.destination, "pull --no-rebase", 3);

        let pull_path = pair.destination.join(".overgit/local/pull.json");
        let install_path = pair.destination.join(".overgit/local/pull-install.json");
        let valid_pull_bytes = fs::read(&pull_path).unwrap();
        let valid_pull: Value = serde_json::from_slice(&valid_pull_bytes).unwrap();
        let conflicted_work = fs::read(pair.destination.join("f")).unwrap();
        (
            pair,
            pull_path,
            install_path,
            valid_pull_bytes,
            valid_pull,
            conflicted_work,
        )
    }

    #[test]
    fn pull_state_journal_rejects_malformed_schemas_and_aborts_valid_journal() {
        let (pair, pull_path, _install_path, valid_pull_bytes, valid_pull, conflicted_work) =
            start_conflicted_pull();
        assert_eq!(valid_pull["version"], 2);
        assert!(valid_pull["rebase_todo"].is_array());
        assert!(valid_pull["force"].is_boolean());
        assert!(valid_pull["materialized"].is_array());
        assert_eq!(valid_pull["before"]["version"], 1);
        assert!(valid_pull["before"]["directories"].is_object());
        assert!(valid_pull["before"]["overlay_shared_indexes"].is_object());
        assert!(valid_pull["before"]["base_shared_indexes"].is_object());

        let remove_top = |key: &str| {
            let mut p = valid_pull.clone();
            p.as_object_mut().unwrap().remove(key);
            p
        };
        let remove_before = |key: &str| {
            let mut p = valid_pull.clone();
            p["before"].as_object_mut().unwrap().remove(key);
            p
        };
        let pull_cases = [
            ("missing rebase_todo", remove_top("rebase_todo")),
            ("missing force", remove_top("force")),
            ("missing materialized", remove_top("materialized")),
            ("wrong pull version", {
                let mut p = valid_pull.clone();
                p["version"] = json!(1);
                p
            }),
            ("unknown pull field", {
                let mut p = valid_pull.clone();
                p["unexpected"] = json!(true);
                p
            }),
            ("missing before.version", remove_before("version")),
            ("wrong before.version", {
                let mut p = valid_pull.clone();
                p["before"]["version"] = json!(2);
                p
            }),
            ("missing before.target_head", remove_before("target_head")),
            ("missing before.directories", remove_before("directories")),
            (
                "missing before.overlay_shared_indexes",
                remove_before("overlay_shared_indexes"),
            ),
            (
                "missing before.base_shared_indexes",
                remove_before("base_shared_indexes"),
            ),
            ("unknown before field", {
                let mut p = valid_pull.clone();
                p["before"]["unexpected"] = json!(true);
                p
            }),
        ];

        for (label, invalid) in pull_cases {
            let raw = serde_json::to_vec(&invalid).unwrap();
            fs::write(&pull_path, &raw).unwrap();
            for cmd in ["pull --abort", "pull --continue"] {
                cli_code(&pair.destination, cmd, 1);
                assert_eq!(
                    fs::read(pair.destination.join("f")).unwrap(),
                    conflicted_work,
                    "{label} {cmd}"
                );
                assert_eq!(fs::read(&pull_path).unwrap(), raw, "{label} {cmd}");
            }
            let report = cli_code(&pair.destination, "doctor --porcelain", 4).json();
            assert!(
                row(&report, &json!({"code": "pull-state-invalid"})).is_some(),
                "{label}: {report}"
            );
        }

        fs::write(&pull_path, &valid_pull_bytes).unwrap();
        cli_code(&pair.destination, "pull --abort", 0);
        assert!(!pull_path.exists());
        assert_file(&pair.destination, "f", b"local overlay\n");
    }

    #[test]
    fn pull_install_journal_rejects_malformed_schemas_and_recovers_valid_journal() {
        let (pair, pull_path, install_path, _valid_pull_bytes, valid_pull, conflicted_work) =
            start_conflicted_pull();
        let valid_install = valid_pull["before"].clone();
        let remove_field = |key: &str| {
            let mut b = valid_install.clone();
            b.as_object_mut().unwrap().remove(key);
            b
        };
        let install_cases = [
            ("missing install version", remove_field("version")),
            ("wrong install version", {
                let mut b = valid_install.clone();
                b["version"] = json!(2);
                b
            }),
            ("missing install target_head", remove_field("target_head")),
            ("missing install directories", remove_field("directories")),
            ("unknown install field", {
                let mut b = valid_install.clone();
                b["unexpected"] = json!(true);
                b
            }),
        ];

        for (label, invalid) in install_cases {
            let raw = serde_json::to_vec(&invalid).unwrap();
            fs::write(&install_path, &raw).unwrap();
            for cmd in ["pull --abort", "pull --continue"] {
                cli_code(&pair.destination, cmd, 1);
                assert_eq!(
                    fs::read(pair.destination.join("f")).unwrap(),
                    conflicted_work,
                    "{label} {cmd}"
                );
                assert_eq!(fs::read(&install_path).unwrap(), raw, "{label} {cmd}");
            }
            let report = cli_code(&pair.destination, "doctor --porcelain", 4).json();
            assert!(
                row(&report, &json!({"code": "pull-state-invalid"})).is_some(),
                "{label}: {report}"
            );
            let status = cli_code(&pair.destination, "status --porcelain", 0).json();
            assert!(status["pull"]["error"].is_string(), "{label}: {status}");
        }

        fs::write(&install_path, serde_json::to_vec(&valid_install).unwrap()).unwrap();
        cli_code(&pair.destination, "pull --abort", 0);
        assert!(!install_path.exists());
        assert!(!pull_path.exists());
        assert_file(&pair.destination, "f", b"local overlay\n");
    }

    #[test]
    fn detached_marker_rejects_malformed_schemas_and_attaches_valid_marker() {
        let sandbox = Sandbox::new(&[("f", b"base\n")]).initialized();
        sandbox.commit_file("f", b"mine\n", "own");
        sandbox.run("detach");

        let marker_path = sandbox.root.join(".overgit/local/detached.json");
        let valid_bytes = fs::read(&marker_path).unwrap();
        let valid: Value = serde_json::from_slice(&valid_bytes).unwrap();
        assert_eq!(valid["version"], 1);
        assert_eq!(valid["complete"], true);
        assert_eq!(valid["auto_attach"], false);

        let cases = [
            ("missing auto_attach", {
                let mut m = valid.clone();
                m.as_object_mut().unwrap().remove("auto_attach");
                m
            }),
            ("missing complete", {
                let mut m = valid.clone();
                m.as_object_mut().unwrap().remove("complete");
                m
            }),
            ("missing version", {
                let mut m = valid.clone();
                m.as_object_mut().unwrap().remove("version");
                m
            }),
            ("wrong version", {
                let mut m = valid.clone();
                m["version"] = json!(2);
                m
            }),
            ("unknown field", {
                let mut m = valid.clone();
                m["unexpected"] = json!(true);
                m
            }),
        ];

        for (label, invalid) in cases {
            let raw = serde_json::to_vec(&invalid).unwrap();
            fs::write(&marker_path, &raw).unwrap();
            sandbox.cli("base status", 1);
            sandbox.assert_file("f", b"base\n");
            assert_eq!(fs::read(&marker_path).unwrap(), raw, "{label}");
            let report = sandbox.cli("doctor --porcelain", 4).json();
            assert!(
                row(&report, &json!({"code": "detach-marker-invalid"})).is_some(),
                "{label}: {report}"
            );
            let status = sandbox.run("status --porcelain").json();
            assert!(status["detach"]["error"].is_string(), "{label}: {status}");
        }

        fs::write(&marker_path, &valid_bytes).unwrap();
        sandbox.run("doctor");
        sandbox.run("attach");
        assert!(!marker_path.exists());
        sandbox.assert_file("f", b"mine\n");
    }
}

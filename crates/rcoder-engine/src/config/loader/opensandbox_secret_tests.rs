//! OpenSandbox 密钥的 `env:NAME` 引用：解析本身用注入的查值函数测；依赖环境变量的那几条在子进程里
//! 走真实的配置加载器，不改本进程的环境变量。
use super::load_config_with_args;
use crate::config::CliArgs;
use crate::config::sections::OpensandboxSandboxConfig;
use clap::Parser as _;
use std::process::Command;

const MODE: &str = "RCODER_TEST_OPENSANDBOX_MODE";
const VARIABLE: &str = "RCODER_TEST_OPENSANDBOX_TOKEN";

/// chart 交付的形态：三个密钥位置上都只有变量名。
fn section_with_env_references() -> OpensandboxSandboxConfig {
    serde_yaml::from_str(
        "token_key_hex: env:TOKEN_KEY\n\
         credential_keys:\n  - key_id: k1\n    secret: env:SIGNING_KEY\n\
         api_keys:\n  - key_id: key-1\n    tenant_id: tenant-a\n    secret: env:API_KEY\n",
    )
    .unwrap()
}

fn environment(values: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
    let values: Vec<(String, String)> = values
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
    move |name| {
        values
            .iter()
            .find(|(known, _)| known == name)
            .map(|(_, value)| value.clone())
    }
}

/// Helm chart 把明文放在 Secret 里经环境注入，配置里只写变量名：三处引用都换成变量的值。
#[test]
fn environment_references_take_the_value_of_the_variable() {
    let mut section = section_with_env_references();
    section
        .resolve_secrets(&environment(&[
            ("TOKEN_KEY", "token-from-env"),
            ("SIGNING_KEY", "signing-from-env"),
            ("API_KEY", "api-from-env"),
        ]))
        .unwrap();
    assert_eq!(section.token_key_hex.expose(), "token-from-env");
    assert_eq!(
        section.credential_keys[0].secret.expose(),
        "signing-from-env"
    );
    assert_eq!(section.api_keys[0].secret.expose(), "api-from-env");
    assert_eq!(section.api_keys[0].tenant_id, "tenant-a", "非密字段不动");
}

/// 直接写明文的配置（dev 专用部署的做法）不受影响；空串也原样留给后面的校验去报。
#[test]
fn literal_secrets_are_left_alone() {
    let mut section: OpensandboxSandboxConfig = serde_yaml::from_str(
        "token_key_hex: aabb\ncredential_keys:\n  - key_id: k1\n    secret: \"\"\napi_keys:\n  - key_id: key-1\n    tenant_id: tenant-a\n    secret: env-ish\n",
    )
    .unwrap();
    section
        .resolve_secrets(&|_| Some("must-not-be-used".to_string()))
        .unwrap();
    assert_eq!(section.token_key_hex.expose(), "aabb");
    assert!(section.credential_keys[0].secret.is_empty());
    assert_eq!(section.api_keys[0].secret.expose(), "env-ish");
}

/// 引用指不到变量（没设，或设成了空串）就失败，并点名是哪个字段、哪个变量。
#[test]
fn a_reference_to_an_unset_or_empty_variable_names_the_field_and_the_variable() {
    // 其余两个变量都有值；`missing` 这一个要么没设，要么设成 `missing_value`。
    let environment_with = |missing: &str, missing_value: Option<&str>| {
        let values: Vec<(String, String)> = ["TOKEN_KEY", "SIGNING_KEY", "API_KEY"]
            .iter()
            .filter_map(|name| {
                let value = if *name == missing {
                    missing_value?
                } else {
                    "x"
                };
                Some((name.to_string(), value.to_string()))
            })
            .collect();
        move |name: &str| {
            values
                .iter()
                .find(|(known, _)| known == name)
                .map(|(_, value)| value.clone())
        }
    };
    for (field, variable) in [
        ("token_key_hex", "TOKEN_KEY"),
        ("credential_keys[0]", "SIGNING_KEY"),
        ("api_keys[0]", "API_KEY"),
    ] {
        let mut section = section_with_env_references();
        let error = section
            .resolve_secrets(&environment_with(variable, None))
            .unwrap_err();
        assert_eq!(
            error,
            format!(
                "opensandbox_sandbox.{field}: environment variable {variable} is not set or empty"
            ),
            "变量没设"
        );

        let mut section = section_with_env_references();
        let error = section
            .resolve_secrets(&environment_with(variable, Some("")))
            .unwrap_err();
        assert_eq!(
            error,
            format!(
                "opensandbox_sandbox.{field}: environment variable {variable} is not set or empty"
            ),
            "变量设成了空串"
        );
    }
}

/// 引用本身写坏了（没有变量名、带了非法字符）不是"明文"，按引用报错。
/// 报错只说清坏在哪一字节，不回显原文：写错的可能是把明文密钥写在了 `env:` 后面。
#[test]
fn a_malformed_reference_is_rejected_without_echoing_it() {
    let cases = [
        (
            "env:",
            "\"env:\" is followed by no variable name; expected env:NAME",
        ),
        (
            "env:BAD-NAME",
            "the variable name after \"env:\" has a character that is not an ASCII letter, digit or \
             underscore at byte 4; expected env:NAME",
        ),
        (
            "env:two words",
            "the variable name after \"env:\" has a character that is not an ASCII letter, digit or \
             underscore at byte 4; expected env:NAME",
        ),
        (
            "env:键",
            "the variable name after \"env:\" has a character that is not an ASCII letter, digit or \
             underscore at byte 1; expected env:NAME",
        ),
    ];
    for (written, reason) in cases {
        let mut section = OpensandboxSandboxConfig {
            token_key_hex: written.into(),
            ..Default::default()
        };
        let error = section
            .resolve_secrets(&|_| Some("x".to_string()))
            .unwrap_err();
        assert_eq!(
            error,
            format!("opensandbox_sandbox.token_key_hex: {reason}"),
            "{written:?}"
        );
        let echoed = written.trim_start_matches("env:");
        assert!(
            echoed.is_empty() || !error.contains(echoed),
            "报错回显了原文：{error}"
        );
        assert_eq!(
            section.token_key_hex.expose(),
            written,
            "写坏的引用不被改写"
        );
    }
}

/// 值的首尾带空白（Secret 里常见的尾部换行）不能悄悄用掉：API key 是按原值算哈希的，
/// 带着换行启动照常成功，调用方却全部 401。按引用报错，不回显值。
#[test]
fn a_value_with_surrounding_whitespace_is_rejected_without_echoing_it() {
    // 值里用一个好认的词（字段名和变量名里都没有它），断言它没进报错
    for value in [
        " s3cret",
        "s3cret ",
        "s3cret\n",
        "\ts3cret",
        "s3cret \n",
        "\n",
    ] {
        let mut section = section_with_env_references();
        let error = section
            .resolve_secrets(&environment(&[("TOKEN_KEY", value)]))
            .unwrap_err();
        assert_eq!(
            error,
            "opensandbox_sandbox.token_key_hex: environment variable TOKEN_KEY starts or ends with whitespace",
            "{value:?}"
        );
        assert!(!error.contains("s3cret"), "报错回显了值：{error}");
        assert_eq!(
            section.token_key_hex.expose(),
            "env:TOKEN_KEY",
            "被拒的值不写进配置"
        );
    }
    // 中间的空白不是问题
    let mut section = section_with_env_references();
    section
        .resolve_secrets(&environment(&[
            ("TOKEN_KEY", "to ken"),
            ("SIGNING_KEY", "x"),
            ("API_KEY", "x"),
        ]))
        .unwrap();
    assert_eq!(section.token_key_hex.expose(), "to ken");
}

/// 在子进程里用真实的加载器加载一份 `token_key_hex: env:<VARIABLE>` 的配置，按 `mode` 决定段落启不启用、
/// 变量设成什么（`None` = 子进程里没有这个变量）。
fn child(mode: &str, enabled: bool, value: Option<&str>) -> std::process::Output {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yml");
    std::fs::write(
        &path,
        format!(
            "projects_dir: /tmp/rcoder-opensandbox-secret-test\nport: 8087\nopensandbox_sandbox:\n  \
             enabled: {enabled}\n  endpoint_authority: rcoder.example:8089\n  token_key_hex: env:{VARIABLE}\n",
        ),
    )
    .unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "config::loader::opensandbox_secret_tests::opensandbox_secret_loader_child_probe",
        ])
        .env("RCODER_CONFIG_FILE", path)
        .env_remove("RCODER_DEPLOY_HOST_REACH")
        .env(MODE, mode);
    match value {
        Some(value) => {
            command.env(VARIABLE, value);
        }
        None => {
            command.env_remove(VARIABLE);
        }
    }
    command.output().unwrap()
}

/// 子进程必须真的跑了那一条探针并且通过。只看退出码不够：探针改名或挪了位置时 `--exact` 一条都匹配不上，
/// libtest 照样返回 0。
fn probe_passed(output: std::process::Output) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "子进程没有通过探针：exit={:?}\n{stdout}\n{stderr}",
        output.status.code()
    );
}

/// 子进程探针：按 `MODE` 加载配置并核对结果。直接跑（没有 `MODE`）时只核对一条默认契约。
#[test]
fn opensandbox_secret_loader_child_probe() {
    let Ok(mode) = std::env::var(MODE) else {
        assert!(OpensandboxSandboxConfig::default().token_key_hex.is_empty());
        return;
    };
    let loaded = std::panic::catch_unwind(|| {
        load_config_with_args(CliArgs::try_parse_from(["rcoder"]).unwrap())
    })
    .expect("配置加载失败要返回错误，不能 panic");
    match mode.as_str() {
        "set" => {
            let config = loaded.expect("变量设了，引用就该解析成功");
            assert_eq!(
                config.opensandbox_sandbox.token_key_hex.expose(),
                "token-from-env"
            );
        }
        "missing" | "empty" => {
            let error = loaded.expect_err("引用指不到变量必须让启动失败");
            let message = format!("{error:#}");
            assert!(
                message.contains("opensandbox_sandbox.token_key_hex") && message.contains(VARIABLE),
                "错误要点名配置字段与变量：{message}"
            );
            assert!(
                !message.contains("env:"),
                "报错里不带配置里的原文：{message}"
            );
        }
        "padded" => {
            let error = loaded.expect_err("值的首尾带空白必须让启动失败");
            let message = format!("{error:#}");
            assert!(
                message.contains("opensandbox_sandbox.token_key_hex")
                    && message.contains("starts or ends with whitespace"),
                "错误要点名配置字段与原因：{message}"
            );
            assert!(
                !message.contains("token-from-env"),
                "报错里不带值：{message}"
            );
        }
        "disabled" => {
            let config = loaded.expect("没启用的段落不需要变量");
            assert_eq!(
                config.opensandbox_sandbox.token_key_hex.expose(),
                format!("env:{VARIABLE}"),
                "没启用就不解析，引用原样留着"
            );
        }
        other => panic!("unknown probe mode {other:?}"),
    }
}

#[test]
fn enabled_section_takes_its_secret_from_the_environment() {
    probe_passed(child("set", true, Some("token-from-env")));
}

#[test]
fn enabled_section_fails_when_the_variable_is_missing() {
    probe_passed(child("missing", true, None));
}

#[test]
fn enabled_section_fails_when_the_variable_is_empty() {
    probe_passed(child("empty", true, Some("")));
}

#[test]
fn enabled_section_fails_when_the_value_has_surrounding_whitespace() {
    probe_passed(child("padded", true, Some("token-from-env\n")));
}

/// 别的进程、CLI 也读同一份配置：没启用的段落里留着引用，不该因为它们没有这些变量而起不来。
#[test]
fn disabled_section_keeps_its_references_and_needs_no_variable() {
    probe_passed(child("disabled", false, None));
}

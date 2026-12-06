//! 租户 env 的落点：沙箱里的 `EXECD_ENVS` 文件（execd 的官方扩展点）。
//!
//! execd 每次启动用户进程时按 `沙箱绑定 < EXECD_ENVS 文件 < 请求自带的 envs` 叠加，bash 会话在
//! 创建时读同一份，PTY 与生命周期 hook 也走它。租户 env 因此不进 Pod 规格、不进 execd 的启动
//! 环境，也不用改写数据面的请求体：rcoder 在实例就绪之后、发布之前，经 execd 自己的文件接口写入。
//!
//! 文件格式是钉版 `runtime/env.go` 的 `parseEnvFile`：
//! - `KEY='…'`：引号内逐字保留，可以跨行——首选形式；
//! - `KEY="…"`：`\n \r \t \\ \"` 是转义，`$NAME` / `${NAME}` 按 execd 自己的环境展开；
//! - `KEY=value`：去掉首尾空白后同样做 `$` 展开。
//!
//! 所以同时含单引号和 `$` 的值无法无损表达，create 时直接拒绝（见 [`check_value`]）。

use rand::RngExt;

/// execd 读 env 文件的路径（上游 `bootstrap.sh` 的默认值）。目录归 root：租户改得了内容，删不掉文件。
pub(super) const EXECD_ENV_FILE: &str = "/opt/opensandbox/.env";
/// 告诉 execd 去哪里读 env 文件的变量名。只是一个路径，不含凭据；沙箱镜像的加固底座关着时，
/// 命令进程会继承到它。
pub(super) const EXECD_ENVS_VAR: &str = "EXECD_ENVS";
const MAX_ENTRIES: usize = 128;
const MAX_KEY_BYTES: usize = 256;
const MAX_VALUE_BYTES: usize = 16 * 1024;
const MAX_FILE_BYTES: usize = 64 * 1024;

/// execd 自己的配置变量（钉版 `isolation/config.go` 的 `execdConfigEnvBlacklist`）。沙箱镜像的加固底座
/// （`[hardening]`）关着时 execd 不从用户进程里剥掉它们：写进 env 文件会原样进到用户进程的环境里，
/// 盖住 execd 自己的那一个，所以在这里直接拒绝。
const RESERVED_NAMES: &[&str] = &[
    "EXECD_ACCESS_TOKEN",
    "JUPYTER_HOST",
    "JUPYTER_TOKEN",
    "EXECD_ISOLATION_CONFIG",
    "EXECD_ENVS",
    "OPENSANDBOX_LIFECYCLE",
    "EXECD_LIFECYCLE_CONFIG",
    "EXECD_RUNTIME_INIT",
];

/// 环境变量名的规则与 Kubernetes 一致（`[-._a-zA-Z][-._a-zA-Z0-9]*`）：上游把 env 交给 Pod，
/// 不合规的名字到那里才失败。
fn is_valid_key(key: &str) -> bool {
    let Some(first) = key.as_bytes().first() else {
        return false;
    };
    let starts_well = first.is_ascii_alphabetic() || matches!(first, b'-' | b'_' | b'.');
    let rest_is_well = key
        .bytes()
        .skip(1)
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    starts_well && rest_is_well
}

/// 这个值能不能原样写进 env 文件。
fn check_value(key: &str, value: &str) -> Result<(), String> {
    if value.contains('\'') && value.contains('$') {
        return Err(format!(
            "env value for {key:?} cannot be delivered to the sandbox: it contains both a single quote and a dollar sign"
        ));
    }
    Ok(())
}

/// create 时的 env 校验，任何副作用之前。请求里的 env 是 map（名字天然不重复）；行上是键值对
/// 列表，所以名字重复也在这里拦。
pub(super) fn validate(env: &[(&str, &str)]) -> Result<(), String> {
    if env.len() > MAX_ENTRIES {
        return Err(format!(
            "env must not contain more than {MAX_ENTRIES} variables"
        ));
    }
    let total: usize = env
        .iter()
        .map(|(key, value)| key.len() + value.len() + 4)
        .sum();
    if total > MAX_FILE_BYTES {
        return Err(format!(
            "env must not exceed {MAX_FILE_BYTES} bytes in total"
        ));
    }
    let mut names: Vec<&str> = env.iter().map(|(key, _)| *key).collect();
    names.sort_unstable();
    if names.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err("env must not contain duplicate names".to_string());
    }
    for &(key, value) in env {
        if key.is_empty() || key.len() > MAX_KEY_BYTES || !is_valid_key(key) {
            return Err(format!(
                "env name {key:?} is not a valid environment variable name"
            ));
        }
        if RESERVED_NAMES.contains(&key) {
            return Err(format!(
                "env name {key:?} is reserved by the sandbox runtime"
            ));
        }
        if value.bytes().any(|byte| byte == 0) {
            return Err(format!("env value for {key:?} must not contain NUL"));
        }
        if value.len() > MAX_VALUE_BYTES {
            return Err(format!(
                "env value for {key:?} exceeds {MAX_VALUE_BYTES} bytes"
            ));
        }
        check_value(key, value)?;
    }
    Ok(())
}

/// 编码成 env 文件内容，逐行 `KEY=…`，顺序同入参（create 传进来的是按字典序的）；
/// 调用前须通过 [`validate`]。
pub(super) fn encode(env: &[(&str, &str)]) -> Result<String, String> {
    let mut file = String::new();
    for &(key, value) in env {
        check_value(key, value)?;
        file.push_str(key);
        file.push('=');
        if !value.contains('\'') {
            file.push('\'');
            file.push_str(value);
            file.push('\'');
        } else {
            file.push('"');
            for character in value.chars() {
                match character {
                    '\\' => file.push_str("\\\\"),
                    '"' => file.push_str("\\\""),
                    '\n' => file.push_str("\\n"),
                    '\r' => file.push_str("\\r"),
                    '\t' => file.push_str("\\t"),
                    other => file.push(other),
                }
            }
            file.push('"');
        }
        file.push('\n');
    }
    Ok(file)
}

/// execd `/files/upload` 的 multipart 体与它的 Content-Type。
pub(super) struct Upload {
    pub content_type: String,
    pub body: Vec<u8>,
}

/// 造 `/files/upload` 的 multipart 体。钉版 `parseUploadForm` 只认文件分片，名字必须是
/// `metadata` 与 `file`，而且都得带 filename。`metadata` 是目标路径的 JSON
/// （`FileMetadata`；不给 owner / group / mode 就保持文件原有的属主与权限）。
pub(super) fn upload(content: &str) -> Upload {
    // 分隔线每次随机：内容是租户给的，不能让它有机会撞上。
    let boundary: String = rand::rng()
        .random::<[u8; 16]>()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let metadata = format!(r#"{{"path":"{EXECD_ENV_FILE}"}}"#);
    let mut body = Vec::with_capacity(content.len() + 320);
    let mut part = |name: &str, filename: &str, media_type: &str, content: &[u8]| {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\nContent-Type: {media_type}\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(content);
        body.extend_from_slice(b"\r\n");
    };
    part(
        "metadata",
        "metadata.json",
        "application/json",
        metadata.as_bytes(),
    );
    part(
        "file",
        "env",
        "application/octet-stream",
        content.as_bytes(),
    );
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    Upload {
        content_type: format!("multipart/form-data; boundary={boundary}"),
        body,
    }
}

#[cfg(test)]
mod tests {
    use super::{EXECD_ENV_FILE, MAX_ENTRIES, encode, upload, validate};

    fn env<'a>(pairs: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
        pairs.to_vec()
    }

    /// 与钉版 `parseUploadForm` 同样的读法：按分隔线切，取每个分部的头与内容。
    /// 一个分部：(头, 内容)。
    type Part = (Vec<(String, String)>, Vec<u8>);

    fn parse_multipart(content_type: &str, body: &[u8]) -> Vec<Part> {
        let boundary = content_type
            .strip_prefix("multipart/form-data; boundary=")
            .unwrap();
        let delimiter = format!("--{boundary}");
        let text = String::from_utf8(body.to_vec()).unwrap();
        text.split(&delimiter)
            .skip(1)
            .filter(|section| section.trim() != "--")
            .map(|section| {
                let (head, content) = section
                    .strip_prefix("\r\n")
                    .unwrap()
                    .split_once("\r\n\r\n")
                    .unwrap();
                let headers = head
                    .split("\r\n")
                    .filter_map(|line| line.split_once(": "))
                    .map(|(name, value)| (name.to_string(), value.to_string()))
                    .collect();
                (
                    headers,
                    content.strip_suffix("\r\n").unwrap().as_bytes().to_vec(),
                )
            })
            .collect()
    }

    fn header<'a>(headers: &'a [(String, String)], name: &str) -> &'a str {
        headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
            .unwrap()
    }

    #[test]
    fn values_without_a_single_quote_take_the_lossless_form() {
        let file = encode(&env(&[
            ("PATH_HINT", "/usr/bin:$HOME \\ \"quoted\""),
            ("TAB", "a\tb\rc"),
        ]))
        .unwrap();
        assert_eq!(
            file, "PATH_HINT='/usr/bin:$HOME \\ \"quoted\"'\nTAB='a\tb\rc'\n",
            "单引号内逐字保留：$、双引号、反斜杠、制表与回车都不转义"
        );
    }

    #[test]
    fn values_with_a_single_quote_are_escaped_in_double_quotes() {
        let file = encode(&env(&[("MSG", "it's a \"test\"\nline two\r\ttab\\end")])).unwrap();
        assert_eq!(
            file,
            "MSG=\"it's a \\\"test\\\"\\nline two\\r\\ttab\\\\end\"\n"
        );
    }

    #[test]
    fn empty_values_and_line_breaks_survive() {
        let file = encode(&env(&[
            ("EMPTY", ""),
            ("MULTILINE", "first\nsecond\r\nthird"),
        ]))
        .unwrap();
        assert_eq!(file, "EMPTY=''\nMULTILINE='first\nsecond\r\nthird'\n");
    }

    #[test]
    fn a_value_with_both_a_quote_and_a_dollar_sign_is_refused() {
        let error = encode(&env(&[("PWD_HINT", "it's $HOME")])).unwrap_err();
        assert!(
            error.contains("both a single quote and a dollar sign"),
            "{error}"
        );
        assert!(error.contains("PWD_HINT"), "{error}");
        // 只有其中一种：可以
        assert!(encode(&env(&[("A", "cost$5")])).is_ok());
        assert!(encode(&env(&[("B", "$HOME")])).is_ok());
        assert!(encode(&env(&[("C", "it's")])).is_ok());
    }

    #[test]
    fn the_key_rules_match_kubernetes() {
        for key in ["OK_NAME", "_PRIVATE", "a.b-c_d", "-dash", ".dot"] {
            assert!(validate(&env(&[(key, "v")])).is_ok(), "{key:?}");
        }
        for key in ["", "1ABC", "with space", "a=b", "中文名"] {
            assert!(validate(&env(&[(key, "v")])).is_err(), "{key:?}");
        }
        let longest = "k".repeat(256);
        assert!(validate(&env(&[(longest.as_str(), "v")])).is_ok());
        let too_long = "k".repeat(257);
        assert!(validate(&env(&[(too_long.as_str(), "v")])).is_err());
    }

    #[test]
    fn the_execd_reserved_names_are_refused() {
        for key in [
            "EXECD_ACCESS_TOKEN",
            "EXECD_ENVS",
            "OPENSANDBOX_LIFECYCLE",
            "JUPYTER_TOKEN",
        ] {
            let error = validate(&env(&[(key, "v")])).unwrap_err();
            assert!(error.contains("reserved"), "{key}: {error}");
        }
        assert!(validate(&env(&[("JUPYTER_HOST_NAME", "v")])).is_ok());
    }

    #[test]
    fn sizes_duplicates_and_nul_are_bounded() {
        let names: Vec<String> = (0..=MAX_ENTRIES)
            .map(|index| format!("V{index:03}"))
            .collect();
        let at_limit: Vec<(&str, &str)> = names[..MAX_ENTRIES]
            .iter()
            .map(|name| (name.as_str(), "x"))
            .collect();
        assert!(validate(&at_limit).is_ok(), "正好到上限可以");
        let over_limit: Vec<(&str, &str)> = names.iter().map(|name| (name.as_str(), "x")).collect();
        assert!(validate(&over_limit).unwrap_err().contains("more than"));

        let value = "x".repeat(16 * 1024);
        let names: Vec<String> = (0..8).map(|index| format!("H{index}")).collect();
        let heavy: Vec<(&str, &str)> = names
            .iter()
            .map(|name| (name.as_str(), value.as_str()))
            .collect();
        assert!(validate(&heavy).unwrap_err().contains("in total"));
        assert!(
            validate(&env(&[("BIG", &"x".repeat(16 * 1024 + 1))]))
                .unwrap_err()
                .contains("exceeds")
        );
        assert!(
            validate(&env(&[("NUL", "a\0b")]))
                .unwrap_err()
                .contains("NUL")
        );
        assert!(
            validate(&env(&[("A", "1"), ("B", "2"), ("A", "3")]))
                .unwrap_err()
                .contains("duplicate")
        );
    }

    #[test]
    fn the_upload_is_a_multipart_form_with_a_metadata_and_a_file_part() {
        let upload = upload("A='1'\n");
        assert!(
            upload
                .content_type
                .starts_with("multipart/form-data; boundary=")
        );
        let parts = parse_multipart(&upload.content_type, &upload.body);
        assert_eq!(parts.len(), 2);
        let (metadata_headers, metadata) = &parts[0];
        assert_eq!(
            header(metadata_headers, "Content-Disposition"),
            "form-data; name=\"metadata\"; filename=\"metadata.json\""
        );
        assert_eq!(header(metadata_headers, "Content-Type"), "application/json");
        assert_eq!(
            metadata.as_slice(),
            format!("{{\"path\":\"{EXECD_ENV_FILE}\"}}").as_bytes()
        );
        let (file_headers, file) = &parts[1];
        assert_eq!(
            header(file_headers, "Content-Disposition"),
            "form-data; name=\"file\"; filename=\"env\""
        );
        assert_eq!(file.as_slice(), b"A='1'\n");
    }

    #[test]
    fn the_boundary_is_random_so_tenant_content_cannot_collide_with_it() {
        let first = upload("--0123456789abcdef0123456789abcdef--");
        let second = upload("x");
        assert_ne!(first.content_type, second.content_type);
    }
}

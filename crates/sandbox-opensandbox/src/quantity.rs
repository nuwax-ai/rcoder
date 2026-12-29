//! Kubernetes 资源数量（`resourceLimits` 的值）→ 核心用的毫核与 MiB。
//!
//! 只认 SDK 与常见客户端会发的写法。不合规的写法返回 `None`，由调用方回 400——上游是把原样
//! 字符串交给 K8s，在那里才失败。

/// CPU：`500m` 是 500 毫核；`1`、`0.5`、`1.25` 是核数。结果必须是正的整毫核。
pub(crate) fn cpu_millicores(value: &str) -> Option<i64> {
    let value = value.trim();
    if let Some(millis) = value.strip_suffix('m') {
        return millis.parse::<i64>().ok().filter(|millis| *millis > 0);
    }
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    if fraction.len() > 3 {
        return None;
    }
    let whole: i64 = if whole.is_empty() {
        0
    } else {
        whole.parse().ok()?
    };
    let fraction: i64 = if fraction.is_empty() {
        0
    } else {
        format!("{fraction:0<3}").parse().ok()?
    };
    let total = whole.checked_mul(1000)?.checked_add(fraction)?;
    (total > 0).then_some(total)
}

/// 内存：`512Mi`、`2Gi`（二进制）、`1G`（十进制）、`1048576`（字节）。向上取整到 MiB。
pub(crate) fn memory_mib(value: &str) -> Option<i64> {
    const MIB: f64 = 1_048_576.0;
    const BINARY: &[(&str, f64)] = &[
        ("Ki", 1024.0),
        ("Mi", MIB),
        ("Gi", 1_073_741_824.0),
        ("Ti", 1_099_511_627_776.0),
        ("Pi", 1_125_899_906_842_624.0),
        ("Ei", 1_152_921_504_606_846_976.0),
    ];
    const DECIMAL: &[(&str, f64)] = &[
        ("k", 1e3),
        ("M", 1e6),
        ("G", 1e9),
        ("T", 1e12),
        ("P", 1e15),
        ("E", 1e18),
    ];
    let value = value.trim();
    let (number, multiplier) = BINARY
        .iter()
        .chain(DECIMAL)
        .find_map(|(suffix, factor)| {
            value
                .strip_suffix(suffix)
                .filter(|stem| !stem.is_empty())
                .map(|stem| (stem, *factor))
        })
        .unwrap_or((value, 1.0));
    let amount: f64 = number.parse().ok()?;
    let bytes = amount * multiplier;
    if !bytes.is_finite() || bytes <= 0.0 {
        return None;
    }
    let mib = (bytes / MIB).ceil();
    (mib >= 1.0 && mib <= i64::MAX as f64).then_some(mib as i64)
}

#[cfg(test)]
mod tests {
    use super::{cpu_millicores, memory_mib};

    #[test]
    fn cpu_accepts_millicores_and_fractional_cores() {
        for (value, expected) in [
            ("500m", 500),
            ("1", 1000),
            (" 2 ", 2000),
            ("0.5", 500),
            ("1.25", 1250),
            (".5", 500),
            ("0.250", 250),
        ] {
            assert_eq!(cpu_millicores(value), Some(expected), "{value}");
        }
    }

    #[test]
    fn cpu_rejects_zero_negative_and_unparseable_values() {
        for value in [
            "0",
            "0m",
            "-1",
            "-500m",
            "0.0005",
            "abc",
            "",
            "m",
            "1.2.3",
            "1 core",
            "99999999999999999999",
        ] {
            assert_eq!(cpu_millicores(value), None, "{value:?}");
        }
    }

    #[test]
    fn memory_accepts_binary_and_decimal_units() {
        for (value, expected) in [
            ("512Mi", 512),
            ("2Gi", 2048),
            ("1G", 954),
            ("1024Ki", 1),
            ("1.5Gi", 1536),
            ("1048576", 1),
            ("1048577", 2),
            ("1e9", 954),
            ("1Ti", 1_048_576),
        ] {
            assert_eq!(memory_mib(value), Some(expected), "{value}");
        }
    }

    #[test]
    fn memory_rejects_zero_negative_and_unparseable_values() {
        for value in ["0", "0Mi", "-1Gi", "abc", "", "Gi", "1MiB", "1 Gi", "1,5Gi"] {
            assert_eq!(memory_mib(value), None, "{value:?}");
        }
    }
}

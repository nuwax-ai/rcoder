// gRPC URL 工具模块（脱敏已移除：日志只有部署方可见）

/// 原样返回 URL（脱敏已移除）。
pub fn mask_url(url: &str) -> String {
    url.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_urls_verbatim() {
        let url = "https://test-code-api.xspaceagi.com/api/anthropic/session-xxx";
        assert_eq!(mask_url(url), url);
    }
}

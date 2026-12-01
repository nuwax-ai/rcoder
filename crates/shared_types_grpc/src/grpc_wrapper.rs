// gRPC 脱敏包装器模块

use std::fmt;

/// ModelProviderConfig 的脱敏包装器
///
/// 由于 Rust 孤儿规则限制，无法直接为 prost 生成的类型实现自定义 Debug。
/// 使用 newtype 模式包装后，可以实现自定义的 Debug 输出（脱敏已移除，原样输出）。
pub struct MaskedModelConfig<'a>(pub &'a crate::grpc::ModelProviderConfig);

impl<'a> fmt::Debug for MaskedModelConfig<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let config = self.0;

        // 不再脱敏：这些日志只有部署方自己可见。
        let api_key = config
            .api_key
            .clone()
            .unwrap_or_else(|| "None".to_string());
        let api_base = config
            .api_base
            .clone()
            .unwrap_or_else(|| "None".to_string());

        f.debug_struct("ModelProviderConfig")
            .field("id", &config.id)
            .field("provider", &config.provider)
            .field("model", &config.model)
            .field("api_key", &api_key)
            .field("api_base", &api_base)
            .field("requires_openai_auth", &config.requires_openai_auth)
            .field("api_protocol", &config.api_protocol)
            .field("wire_api", &config.wire_api)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_model_config_formatting_keeps_raw_values() {
        // 创建测试用的 ModelProviderConfig
        let config = crate::grpc::ModelProviderConfig {
            id: "198".to_string(),
            provider: "test-provider".to_string(),
            model: "test-model".to_string(),
            api_key: Some("785c26a9affc49c99d6d13f8be5836bc".to_string()),
            api_base: Some(
                "https://test-code-api.xspaceagi.com/api/anthropic/session-xxx".to_string(),
            ),
            requires_openai_auth: Some(true),
            api_protocol: Some("anthropic".to_string()),
            wire_api: None,
        };

        let masked = MaskedModelConfig(&config);
        let output = format!("{:?}", masked);

        // 脱敏已移除：api_key 与 api_base 原样输出。
        assert!(output.contains("785c26a9affc49c99d6d13f8be5836bc"), "{output}");
        assert!(output.contains("test-code-api.xspaceagi.com"), "{output}");
        assert!(output.contains("/api/anthropic/session-xxx"), "{output}");

        println!("Debug output: {}", output);
    }
}

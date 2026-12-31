use anyhow::{anyhow, bail, Result};
use async_trait::async_trait;
use lizi_context::CompiledContext;
use lizi_llm::{CompletionOptions, LlmCompletion, LlmProvider, ModelCapabilities, OpenAiCompatProvider};
use lizi_protocol::{Role, ToolSpec, Usage};
use serde_json::{json, Value};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const API_ENV: [&str; 3] = ["LIZI_LEARNING_API_BASE", "LIZI_LEARNING_API_KEY", "LIZI_LEARNING_MODEL"];

tokio::task_local! {
    static ACTIVE_PROVIDER: Arc<dyn LlmProvider>;
}

/// Bind exactly one selected provider to the coordinator's future. Concurrent
/// projects and unrelated spawned tasks cannot inherit this binding.
pub async fn with_provider<F: Future>(provider: Arc<dyn LlmProvider>, f: F) -> F::Output {
    ACTIVE_PROVIDER.scope(provider, f).await
}

#[derive(Default)]
pub(super) struct CallReceipt {
    pub attempts: usize,
    pub usage: Option<Value>,
    pub details: Value,
}

enum Route {
    Api(Arc<dyn LlmProvider>),
}

pub(super) struct ScopedProvider {
    route: Route,
    request: String,
    receipt: Arc<Mutex<CallReceipt>>,
}

impl ScopedProvider {
    pub fn new(request: String, receipt: Arc<Mutex<CallReceipt>>) -> Result<Self> {
        let provider = match ACTIVE_PROVIDER.try_with(Arc::clone) {
            Ok(provider) => provider,
            Err(_) => explicit_cli_provider()?,
        };
        if !matches!(provider.provider_name(), "openai_compat" | "openai_responses" | "anthropic")
            || provider.model_name().trim().is_empty()
        {
            bail!("学习需要在模型管理中选择已配置的真实 API 模型；模拟模型不可用于学习。");
        }
        Ok(Self { route: Route::Api(provider), request, receipt })
    }

    fn provider(&self) -> &dyn LlmProvider {
        match &self.route {
            Route::Api(provider) => provider.as_ref(),
        }
    }

    pub(super) fn request_timeout(&self) -> Duration {
        self.provider().learning_request_timeout()
    }

    fn begin(&self) -> Result<()> {
        let mut receipt = self.receipt.lock().map_err(|_| anyhow!("inference receipt lock poisoned"))?;
        if receipt.attempts != 0 {
            bail!("only one model dispatch per inference session is permitted");
        }
        receipt.attempts += 1;
        receipt.details = json!({"route": "api", "model_dispatches": 1, "status": "started"});
        Ok(())
    }
}

fn explicit_cli_provider() -> Result<Arc<dyn LlmProvider>> {
    let is_cli = std::env::current_exe().ok().is_some_and(|path| {
        path.file_stem().and_then(|name| name.to_str()).is_some_and(|name| name.eq_ignore_ascii_case("lizi-learn"))
    });
    if !is_cli {
        bail!("学习需要在模型管理中选择已配置的真实 API 模型。");
    }
    let [base, key, model] = API_ENV.map(std::env::var_os);
    let (Some(base), Some(key), Some(model)) = (base, key, model) else {
        bail!("请配置 CLI 学习 API 的三个环境变量：LIZI_LEARNING_API_BASE、LIZI_LEARNING_API_KEY、LIZI_LEARNING_MODEL。");
    };
    let base = base.into_string().map_err(|_| anyhow!("learning API base is invalid UTF-8"))?;
    let key = key.into_string().map_err(|_| anyhow!("learning API key is invalid UTF-8"))?;
    let model = model.into_string().map_err(|_| anyhow!("learning API model is invalid UTF-8"))?;
    if !(base.starts_with("https://") || base.starts_with("http://"))
        || key.trim().is_empty()
        || model.is_empty()
        || !model.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '/' | ':'))
    {
        bail!("invalid explicit learning API configuration");
    }
    Ok(Arc::new(OpenAiCompatProvider::new(base, key, model)))
}

#[async_trait]
impl LlmProvider for ScopedProvider {
    fn provider_name(&self) -> &str {
        self.provider().provider_name()
    }

    fn model_name(&self) -> &str {
        self.provider().model_name()
    }

    fn capabilities(&self) -> ModelCapabilities {
        let mut capabilities = self.provider().capabilities();
        capabilities.tools = Some(false);
        capabilities.vision = Some(false);
        capabilities
    }

    async fn complete(
        &self,
        ctx: &CompiledContext,
        tools: &[ToolSpec],
        opts: &CompletionOptions,
        on_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
        _on_reasoning_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
    ) -> Result<LlmCompletion> {
        if !tools.is_empty()
            || ctx.immutable_prefix != super::SYSTEM_PROMPT
            || ctx.messages.iter().any(|message| {
                !message.images.is_empty() || !message.tool_calls.is_empty()
                    || !matches!(message.role, Role::User | Role::System)
            })
        {
            bail!("unexpected instructions, tools, attachments or execution history in inference context");
        }
        let mut scoped_context = ctx.clone();
        // Only the coordinator-supplied JSON can leave the isolated session.
        scoped_context.messages.retain(|message| message.role == Role::User && message.content == self.request);
        if scoped_context.messages.len() != 1 {
            bail!("learning request missing or duplicated in inference context");
        }
        self.begin()?;
        let started = Instant::now();
        let mut ignore_reasoning = |_: &str| {};
        let mut ignore_delta = |_: &str| {};
        let timeout = self.request_timeout();
        let local_learning = timeout == Duration::from_secs(900);
        let result = tokio::time::timeout(
            timeout,
            lizi_llm::with_learning_request(self.provider().complete(
                &scoped_context, &[], opts, &mut ignore_delta, &mut ignore_reasoning,
            )),
        ).await;
        let mut receipt = self.receipt.lock().map_err(|_| anyhow!("inference receipt lock poisoned"))?;
        receipt.details = json!({
            "route": "api",
            "model_dispatches": 1,
            "http_attempts": null,
            "http_attempt_limit": if local_learning { Some(1) } else { None },
            "http_attempts_note": "The provider does not return individual HTTP attempt counters",
            "timeout_seconds": timeout.as_secs(),
            "elapsed_ms": started.elapsed().as_millis() as u64,
            "tools_exposed": 0
        });
        let completion = match result {
            Ok(Ok(completion)) => completion,
            Ok(Err(error)) => {
                let (code, reason) = api_error_class(&error);
                receipt.details["status"] = json!("failed");
                receipt.details["failure_code"] = json!(code);
                receipt.details["failure_reason"] = json!(reason);
                bail!(reason);
            }
            Err(_) => {
                receipt.details["status"] = json!("timed_out");
                receipt.details["failure_code"] = json!("timeout");
                receipt.details["failure_reason"] = json!("standard API inference timed out");
                bail!("standard API inference timed out");
            }
        };
        receipt.usage = api_usage(&completion.usage);
        receipt.details["tool_calls"] = json!(completion.tool_calls.len());
        if !completion.tool_calls.is_empty() {
            receipt.details["status"] = json!("blocked_tool_call");
            receipt.details["failure_reason"] = json!("standard API model attempted an unavailable tool");
            bail!("standard API model attempted an unavailable tool");
        }
        if completion.content.trim().is_empty() {
            receipt.details["status"] = json!("empty_output");
            receipt.details["failure_reason"] = json!("standard API model returned empty output");
            bail!("standard API model returned empty output");
        }
        receipt.details["status"] = json!("completed");
        drop(receipt);
        on_delta(&completion.content);
        Ok(LlmCompletion { reasoning: None, ..completion })
    }
}

fn api_error_class(error: &anyhow::Error) -> (&'static str, &'static str) {
    // Provider bodies may echo input or credentials. Record categories only.
    let error = error.to_string().to_ascii_lowercase();
    if error.contains("401") || error.contains("403") || error.contains("unauthorized") {
        ("authorization", "standard API authorization failed")
    } else if error.contains("429") || error.contains("rate limit") {
        ("rate_limit", "standard API rate limit exceeded")
    } else if error.contains("timeout") || error.contains("timed out") || error.contains("408") {
        ("timeout", "standard API transport timed out")
    } else if error.contains("connect") || error.contains("network") {
        ("network", "standard API transport connection failed")
    } else {
        ("request_failed", "standard API request or completion failed")
    }
}

fn api_usage(usage: &Usage) -> Option<Value> {
    // lizi-llm uses zero raw input when a provider omits input usage. Its
    // calculated token and price estimates remain internal to Runtime budgets.
    if usage.raw_input_tokens == 0 {
        return None;
    }
    Some(json!({
        "source": "lizi-llm normalized API usage",
        "raw_input_tokens": usage.raw_input_tokens,
        "input_tokens": usage.input_tokens,
        "output_tokens": usage.output_tokens,
        "cache_read_tokens": usage.cache_read_tokens,
        "cache_write_tokens": usage.cache_write_tokens,
        "token_counts_or_tariff_may_be_estimated": usage.estimated
    }))
}

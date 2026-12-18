//! Browser-only consent UI. Never echo pairing input, OAuth state,
//! client secrets or unvalidated request parameters.
use super::{PAIRING_ATTEMPTS, STANDARD};
use crate::config::Config;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use base64::Engine;
use sha2::{Digest, Sha256};
use url::Url;

// Normalize checkout line endings for the browser's inline style hash.
static STYLE: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| include_str!("consent.css").replace("\r\n", "\n"));

pub(crate) fn style_hash() -> String {
    STANDARD.encode(Sha256::digest(STYLE.as_bytes()))
}

fn page(status: StatusCode, title: &str, content: &str) -> Response {
    let css = &*STYLE;
    let html = format!(
        r##"<!doctype html>
<html lang="zh-CN"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>ForgeMCP · {title}</title><style>{css}</style></head>
<body><main><header class="brand-bar"><div class="brand">
<svg class="brand-mark" viewBox="0 0 40 40" width="32" height="32"
 aria-hidden="true" focusable="false">
<defs>
<linearGradient id="fm-bg" x1="0" y1="0" x2="1" y2="1">
<stop offset="0" stop-color="#282D37"/>
<stop offset="1" stop-color="#161920"/>
</linearGradient>
<linearGradient id="fm-accent" x1="0" y1="0" x2="1" y2="1">
<stop offset="0" stop-color="#FF8A54"/>
<stop offset="1" stop-color="#E25420"/>
</linearGradient>
</defs>
<path class="mark-bg" d="M9 0H31Q40 0 40 9V31Q40 40 31 40H9Q0 40 0 31V9Q0 0 9 0Z"/>
<path class="mark-fg" d="M10 9H30L27.2 14H15.8V18.2H24.4L21.6 23H15.8V30.5H10Z"/>
<path class="mark-accent" d="M22.8 25.2H32L29.2 30.5H20Z"/>
</svg><span class="brand-name">ForgeMCP</span></div>
<span class="scope-tag">本机授权</span></header>
<h1>{title}</h1>
{content}</main></body></html>"##
    );
    (status, Html(html)).into_response()
}

pub(crate) enum Problem {
    Registration,
    InvalidRequest,
    Origin,
    Expired,
    BrowserExpired,
    InvalidConfirmation,
    AttemptsExhausted,
    Busy,
}

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        use StatusCode as S;
        crate::diagnostics::result(match self {
            Self::Registration => "unknown-app",
            Self::InvalidRequest => "invalid_request",
            Self::Origin => "origin",
            Self::Expired => "form-expired",
            Self::BrowserExpired => "browser-expired",
            Self::InvalidConfirmation => "invalid-confirmation",
            Self::AttemptsExhausted => "attempts",
            Self::Busy => "busy",
        });
        let (status, title, reason, next) = match self {
            Self::Registration => (
                S::BAD_REQUEST,
                "找不到这条 Gemini 注册",
                "当前服务没有这条应用记录。请先确认使用的是原 Windows 账户、原公网域名和 Gemini 自动注册模式。",
                "先从 Gemini 原应用重新连接。如果仍显示此页，之前的注册可能未保存或已被清除。请在 Connected Apps 中移除旧应用，再用面板里的地址添加一次。以后重启只需重新配对。",
            ),
            Self::InvalidRequest => (
                S::BAD_REQUEST,
                "授权请求无效",
                "连接信息不完整或与当前服务不匹配，本次请求未获授权。",
                "请从原应用重新发起连接。若仍然失败，请核对服务器地址和回调设置。",
            ),
            Self::Origin => (
                S::FORBIDDEN,
                "无法确认授权请求的来源",
                "请求来源与本机配置的公网地址不符或缺少必要的来源信息。本次请求未获授权。",
                "请核对面板中的公网 HTTPS 地址，从原应用重新连接。若仍失败，请检查反向代理是否保留了 Origin 请求头。",
            ),
            Self::Expired => (
                S::BAD_REQUEST,
                "此授权页已失效",
                "页面可能已超过 5 分钟有效期，或这次提交已经处理过。",
                "请回到发起连接的应用查看状态。若尚未连接，请重新发起授权，不要刷新或重复提交旧页面。",
            ),
            Self::BrowserExpired => (
                S::FORBIDDEN,
                "请重新确认连接",
                "无法验证这台浏览器保存的授权，本次请求未获授权。",
                "请回到 Gemini 原应用重新发起连接，按新页面的提示配对。",
            ),
            Self::InvalidConfirmation => (
                S::FORBIDDEN,
                "无法确认本次操作",
                "提交的内容与授权页面不符，本次请求未获授权。",
                "请关闭此页，从原应用重新发起连接。只使用自己打开的授权页。",
            ),
            Self::AttemptsExhausted => (
                S::FORBIDDEN,
                "本次配对已结束",
                "配对码连续 3 次未通过验证。本次请求未获授权。",
                "请回到发起连接的应用重新连接，再从本机 ForgeMCP 面板复制当前配对码。无需删除应用。",
            ),
            Self::Busy => (
                S::TOO_MANY_REQUESTS,
                "暂时无法处理授权",
                "本机服务正在处理较多连接，本次请求未获授权。",
                "请稍后从原应用重新发起连接，避免重复打开授权页。",
            ),
        };
        page(
            status,
            title,
            &format!(
                r#"<div class="problem"><div class="problem-alert"><svg class="status-icon" viewBox="0 0 16 16" width="16" height="16" aria-hidden="true" focusable="false"><circle cx="8" cy="8" r="6.5"/><path d="M8 4.7v3.9"/><circle class="icon-dot" cx="8" cy="11.2" r="0.85"/></svg><p class="reason">{reason}</p></div><section class="next"><strong class="next-title">下一步</strong><p>{next}</p></section>
<small class="security-note">请勿转发授权链接或配对码。</small></div>"#
            ),
        )
    }
}

pub(super) struct FormPage {
    pub redirect: String,
    pub returning: bool,
    pub attempts_left: u8,
    pub remember: Option<bool>,
}

impl FormPage {
    pub fn render(&self, config: &Config, nonce: &str) -> Response {
        let retry = self.attempts_left < PAIRING_ATTEMPTS;
        // Dynamic registration already validates the full Google redirect.
        // A custom client's callback may have private query parameters.
        let destination = if config.dynamic() {
            self.redirect.clone()
        } else {
            Url::parse(&self.redirect)
                .expect("validated redirect")
                .origin()
                .ascii_serialization()
        };
        let destination = destination
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        let access = match config.max_access.as_str() {
            "sandboxed-exec" => "编辑文件、隔离执行命令和受控 Git",
            "edit" => "读取和编辑文件",
            _ => "只读",
        };
        // A custom profile ID can only contain lowercase ASCII, digits and '-'.
        let profile = if config.client == "gemini" {
            "Gemini 网页版"
        } else {
            &config.client
        };
        let (title, fields, action) = if self.returning {
            (
                "继续连接 Gemini？",
                String::from(
                    r#"<section class="confirm-note"><div class="confirm-head"><svg class="status-icon" viewBox="0 0 16 16" width="15" height="15" aria-hidden="true" focusable="false"><path d="M8 1.5 2.5 3.8v4.1c0 3.3 2.3 5.9 5.5 6.6 3.2-.7 5.5-3.3 5.5-6.6V3.8L8 1.5Z"/><path d="M5.6 8.2 7.3 9.9 10.6 6.4"/></svg><span class="confirm-label">待你确认</span></div><p>已识别此浏览器，无需配对码。请核对当前 Google 账号，仅在你刚刚发起连接时继续。</p></section>"#,
                ),
                "继续连接",
            )
        } else {
            (
                "允许连接到这台电脑？",
                self.pairing_fields(config, retry),
                "允许连接",
            )
        };
        // A browser uses the first submit button for Enter in the pairing field.
        let content = format!(
            r#"<p class="lead">此应用只能访问你已授权的项目，实际权限还受各项目设置限制。</p>
<dl class="summary"><div class="detail-row detail-app"><dt>连接应用</dt><dd class="app-value">{profile}</dd></div>
<div class="detail-row detail-access"><dt>权限上限</dt><dd class="access-value">{access}</dd></div>
<div class="detail-row detail-url"><dt>返回地址</dt><dd class="url-value">{destination}</dd></div></dl>
<form method="post" action="/authorize" autocomplete="off">
<input type="hidden" name="nonce" value="{nonce}">
{fields}
<footer><button type="submit" name="decision" value="allow">{action}</button>
<button type="submit" name="decision" value="deny" formnovalidate>取消</button></footer>
</form>"#
        );
        let mut response = page(
            if retry {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::OK
            },
            title,
            &content,
        );
        // Include the same-origin Origin on every form POST, including retries,
        // without sending the OAuth query in Referer. Redirects use no-referrer.
        response.headers_mut().insert(
            header::REFERRER_POLICY,
            HeaderValue::from_static("strict-origin"),
        );
        response
    }

    fn pairing_fields(&self, config: &Config, retry: bool) -> String {
        let tab = if config.client == "gemini" {
            "Gemini"
        } else {
            "其他 MCP 客户端"
        };
        let reveal = if config.dynamic() {
            "显示配对码"
        } else {
            "显示凭据"
        };
        let (attributes, message) = if retry {
            (
                r#"autofocus aria-invalid="true" aria-describedby="pairing-error hint""#,
                format!(
                    r#"<p id="pairing-error" role="alert">配对码不正确，本次未授权。还可尝试 {} 次。</p>"#,
                    self.attempts_left
                ),
            )
        } else {
            (r#"aria-describedby="hint""#, String::new())
        };
        let remember = match self.remember {
            Some(selected) => {
                let checked = if selected { " checked" } else { "" };
                format!(
                    r#"<div class="remember-card"><label class="remember"><input type="checkbox" name="remember" value="yes"{checked}>记住此连接和浏览器 30 天</label>
<small class="remember-hint">本机会保留最近一次配对的应用注册。不勾选时，重启服务后在原应用输入新配对码即可。勾选后可自动续连，仅限个人电脑。</small></div>"#
                )
            }
            None => String::new(),
        };
        format!(
            r#"<section class="pairing-section"><label class="field-label" for="pairing">本机配对码</label>
<input id="pairing" name="pairing" type="password" required pattern="[0-9a-f]{{32}}" enterkeyhint="go"
 autocomplete="off" spellcheck="false" autocapitalize="none" placeholder="粘贴 32 位配对码"
 title="请从面板复制完整的 32 位配对码，只含数字和小写字母 a 至 f" {attributes}>
{message}
<small id="hint" class="field-hint">在本机 ForgeMCP 中打开「连接设置 → {tab} → {reveal}」，复制完整的 32 位配对码。服务重启后请使用新码。</small>
<small class="security-note">请核对网页域名，勿将配对码发给 AI 或他人。本页从首次打开起 5 分钟内有效。</small></section>
{remember}"#
        )
    }
}

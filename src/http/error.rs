//! 统一错误体与状态码映射。
//!
//! 契约见 `specs/api.md`「公共约定」「状态码约定」：错误体恒为
//! `{"message":"...","request_id":"..."}`，`Content-Type` 为
//! `application/vnd.git-lfs+json`；401 额外带 `LFS-Authenticate` 与标准
//! `WWW-Authenticate`（浏览器靠后者弹 Basic 登录框）。request id 与响应头保持同值，
//! 便于客户端报障时直接对日志。

use axum::body::Body;
use axum::http::header;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use thiserror::Error;

use super::{LFS_MEDIA_TYPE, REQUEST_ID_HEADER, RequestId};
use crate::store::StoreError;

/// 401 的认证挑战头；头名与取值由 `specs/api.md` 固定（git-lfs 客户端只认它）。
const AUTHENTICATE_HEADER: &str = "lfs-authenticate";
/// 标准认证挑战头：浏览器只认 `WWW-Authenticate` 才会弹 Basic 登录框，
/// `/admin` 这类网页端点依赖它；与 `lfs-authenticate` 同时下发，互不冲突。
const AUTHENTICATE_CHALLENGE: &str = "Basic realm=\"netdisk-lfs\"";

/// LFS 错误体。
#[derive(Debug, Serialize)]
struct ErrorBody<'a> {
    message: &'a str,
    request_id: &'a str,
}

/// 协议层错误；每个变体对应 `specs/api.md`「状态码约定」里的一个状态码。
///
/// 只在 HTTP 边界使用：handler 里 `?` 上来后由本模块统一成 JSON 错误体，
/// 不把 `StoreError` 的 Display 直接当响应（那样会漏掉 `Content-Type` 与 request id）。
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ApiError {
    /// 400：请求体非法、oid 格式错、批次超出上限。
    #[error("{0}")]
    BadRequest(String),
    /// 401：未认证或凭据无效。
    #[error("{0}")]
    Unauthorized(String),
    /// 403：角色不足（只读账号尝试上传）。
    #[error("{0}")]
    Forbidden(String),
    /// 404：对象不存在。
    #[error("{0}")]
    NotFound(String),
    /// 409：与现有状态冲突（用户名已被占用、删除最后一个管理员等）。
    #[error("{0}")]
    Conflict(String),
    /// 415：请求体的媒体类型不受支持（管理端点只接受 JSON 或表单）。
    ///
    /// 单独一个状态码而不是 400：客户端要能区分「格式对但类型不对」，
    /// 这也正是挡住 `text/plain` 绕 CORS 预检的关卡。
    #[error("{0}")]
    UnsupportedMediaType(String),
    /// 416：`Range` 语法合法但起点越界（RFC 9110 §15.5.17）。
    ///
    /// `api.md` 的状态码表没有 416（它只约束「单区间 206 / 多区间 200」），但把越界
    /// 请求当 200 全量返回会欺骗按区间续传的客户端；这里按 HTTP 语义回 416 并带
    /// `Content-Range: bytes */{total}`。
    #[error("Range 越界：请求起点超出对象大小（对象共 {total} 字节）")]
    RangeNotSatisfiable {
        /// 对象总字节数，用于回写 `Content-Range`。
        total: u64,
    },
    /// 422：超出单对象上限，或哈希/大小不符。
    #[error("{0}")]
    Unprocessable(String),
    /// 502：`bdpan` 调用失败。
    #[error("{0}")]
    BadGateway(String),
    /// 429：登录失败或注册请求过于频繁（进程内限速）。
    #[error("{message}")]
    TooManyRequests {
        /// 面向客户端的说明。
        message: String,
        /// 建议的重试间隔（秒），写进 `Retry-After` 响应头。
        retry_after_secs: u64,
    },
    /// 503：网盘不可用或 token 失效。
    #[error("{0}")]
    Unavailable(String),
    /// 500：服务端内部错误（本地 IO 等）。
    #[error("{0}")]
    Internal(String),
}

impl ApiError {
    /// 对应的 HTTP 状态码。
    pub(crate) fn status(&self) -> StatusCode {
        match self {
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::Unauthorized(_) => StatusCode::UNAUTHORIZED,
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::Conflict(_) => StatusCode::CONFLICT,
            Self::UnsupportedMediaType(_) => StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Self::RangeNotSatisfiable { .. } => StatusCode::RANGE_NOT_SATISFIABLE,
            Self::Unprocessable(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Self::TooManyRequests { .. } => StatusCode::TOO_MANY_REQUESTS,
            Self::BadGateway(_) => StatusCode::BAD_GATEWAY,
            Self::Unavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// 面向客户端的失败原因，同时用作日志里的错误摘要。
    pub(crate) fn message(&self) -> &str {
        match self {
            Self::BadRequest(message)
            | Self::Unauthorized(message)
            | Self::Forbidden(message)
            | Self::NotFound(message)
            | Self::Conflict(message)
            | Self::UnsupportedMediaType(message)
            | Self::Unprocessable(message)
            | Self::BadGateway(message)
            | Self::Unavailable(message)
            | Self::Internal(message) => message,
            Self::TooManyRequests { message, .. } => message,
            // 具体字节数只在日志/Display 里给出，回给客户端的 message 保持简短。
            Self::RangeNotSatisfiable { .. } => "Range 越界：请求起点超出对象大小",
        }
    }

    /// 用请求级 id 构造错误响应；响应头与响应体里的 id 保持一致。
    ///
    /// 同时设置 `x-request-id` 响应头：外层中间件看到头已存在就保留（`or_insert`），
    /// 因此错误响应在脱离中间件的单测里也是自洽的。
    pub(crate) fn into_response_with(self, request_id: &RequestId) -> Response {
        let status = self.status();
        let body = match serde_json::to_vec(&ErrorBody {
            message: self.message(),
            request_id: request_id.as_str(),
        }) {
            Ok(body) => body,
            // 两个 `&str` 字段的序列化不会失败；真失败时退化成固定文案，
            // 但 request id 必须保留，否则客户端无从对账。
            Err(error) => {
                tracing::error!(error = %error, "序列化错误响应失败");
                format!(r#"{{"message":"internal error","request_id":"{}"}}"#, request_id.as_str())
                    .into_bytes()
            },
        };

        let mut response = Response::new(Body::from(body));
        let headers = response.headers_mut();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(LFS_MEDIA_TYPE));
        if let Ok(value) = HeaderValue::from_str(request_id.as_str()) {
            headers.insert(REQUEST_ID_HEADER, value);
        }
        match &self {
            Self::Unauthorized(_) => {
                headers
                    .insert(AUTHENTICATE_HEADER, HeaderValue::from_static(AUTHENTICATE_CHALLENGE));
                headers.insert(
                    header::WWW_AUTHENTICATE,
                    HeaderValue::from_static(AUTHENTICATE_CHALLENGE),
                );
            },
            Self::TooManyRequests { retry_after_secs, .. } => {
                // RFC 9110 §10.2.3：429 应告诉客户端多久后可以重试。
                if let Ok(value) = HeaderValue::from_str(&retry_after_secs.to_string()) {
                    headers.insert(header::RETRY_AFTER, value);
                }
            },
            Self::RangeNotSatisfiable { total } => {
                // RFC 9110：416 必须告诉客户端「当前表示有多大」，客户端据此重算区间。
                if let Ok(value) = HeaderValue::from_str(&format!("bytes */{total}")) {
                    headers.insert(header::CONTENT_RANGE, value);
                }
            },
            _ => {},
        }
        *response.status_mut() = status;
        response
    }
}

impl IntoResponse for ApiError {
    /// 兜底路径：没有请求上下文时自造一个 id，保证错误体结构永远完整。
    fn into_response(self) -> Response {
        self.into_response_with(&RequestId::generate())
    }
}

/// 给响应补上 401 的认证挑战头。
///
/// 账户库故障（503）也要带它：客户端需要知道该用哪套凭据重试，而不是误以为
/// 这个端点不需要认证。
pub(crate) fn with_auth_challenge(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(AUTHENTICATE_HEADER, HeaderValue::from_static(AUTHENTICATE_CHALLENGE));
    headers.insert(header::WWW_AUTHENTICATE, HeaderValue::from_static(AUTHENTICATE_CHALLENGE));
    response
}

/// 存储层错误到 HTTP 状态码的映射（api.md「状态码约定」）。
///
/// 同 crate 内 `StoreError` 变体已知，match 不收 `_` 分支：将来新增变体会在此处
/// 编译失败，逼着补映射，避免新错误被悄悄归到 500。
impl From<StoreError> for ApiError {
    fn from(source: StoreError) -> Self {
        let message = source.to_string();
        match source {
            StoreError::NotFound { .. } => Self::NotFound(message),
            StoreError::HashMismatch { .. } => Self::Unprocessable(message),
            StoreError::Backend { .. } => Self::BadGateway(message),
            // 暂时性传输中断可重试；用 503 让客户端知道稍后重试可能成功，而不是
            // 把它误认为对象本身有问题（422）或服务端内部错误（500）。
            StoreError::Interrupted { .. } => Self::Unavailable(message),
            StoreError::Io { .. } => Self::Internal(message),
            StoreError::Unimplemented { .. } => Self::Unavailable(message),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ApiError;
    use crate::store::StoreError;
    use axum::http::StatusCode;

    #[test]
    fn given_interrupted_or_backend_when_mapped_then_503_and_502() {
        let interrupted =
            StoreError::Interrupted { message: "连接中断".to_owned(), source: None };
        let backend = StoreError::Backend { message: "bdpan 失败".to_owned(), source: None };

        assert_eq!(ApiError::from(interrupted).status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(ApiError::from(backend).status(), StatusCode::BAD_GATEWAY);
    }
}

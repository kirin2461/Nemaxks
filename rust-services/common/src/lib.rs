//! Общие части сервисов: проверка service token для gRPC и экранирование LIKE.
//!
//! Все внутренние gRPC-сервисы (audit, search, data) принимают вызовы только с
//! заголовком `authorization: Bearer <GRPC_SERVICE_TOKEN>`. Health-check
//! остаётся без токена, чтобы оркестратор мог проверять живость.

use tonic::{Request, Status};

/// Минимальная длина токена. Короткий секрет легко подобрать перебором.
pub const MIN_TOKEN_LEN: usize = 32;

/// Читает `GRPC_SERVICE_TOKEN`. Без токена или с коротким токеном сервис не стартует.
pub fn load_service_token() -> Result<String, String> {
    let token = std::env::var("GRPC_SERVICE_TOKEN")
        .map_err(|_| "GRPC_SERVICE_TOKEN must be set".to_string())?;
    if token.len() < MIN_TOKEN_LEN {
        return Err(format!(
            "GRPC_SERVICE_TOKEN must be at least {} characters",
            MIN_TOKEN_LEN
        ));
    }
    Ok(token)
}

/// Interceptor, который требует точного совпадения заголовка authorization.
pub fn auth_interceptor(
    token: String,
) -> impl Fn(Request<()>) -> Result<Request<()>, Status> + Clone + Send + Sync + 'static {
    let expected = format!("Bearer {}", token);
    move |req: Request<()>| {
        let presented = req
            .metadata()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if constant_time_eq(presented.as_bytes(), expected.as_bytes()) {
            Ok(req)
        } else {
            Err(Status::unauthenticated("invalid service token"))
        }
    }
}

/// Сравнение без раннего выхода, чтобы не утекало, сколько префикса совпало.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Экранирует спецсимволы LIKE/ILIKE, чтобы пользовательский ввод `%` и `_`
/// не работал как шаблон. Использовать вместе с `ESCAPE '\'` в SQL.
pub fn escape_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for c in input.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_like_escapes_wildcards() {
        assert_eq!(escape_like("50%_off\\"), "50\\%\\_off\\\\");
        assert_eq!(escape_like("plain"), "plain");
    }

    #[test]
    fn constant_time_eq_works() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
    }

    #[test]
    fn interceptor_rejects_missing_and_wrong_tokens() {
        let token = "x".repeat(MIN_TOKEN_LEN);
        let mut intercept = auth_interceptor(token.clone());
        assert!(intercept(Request::new(())).is_err());
        let mut bad = Request::new(());
        bad.metadata_mut().insert("authorization", "Bearer wrong".parse().unwrap());
        assert!(intercept(bad).is_err());
        let mut good = Request::new(());
        good.metadata_mut()
            .insert("authorization", format!("Bearer {}", token).parse().unwrap());
        assert!(intercept(good).is_ok());
    }
}

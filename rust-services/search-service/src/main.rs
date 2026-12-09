//! Search service: поиск по сообщениям каналов (индекс в PostgreSQL) и по личным сообщениям.
//!
//! Индекс `message_search_index` заполняется через IndexMessage. Поиск всегда
//! сверяется с таблицей `messages` (deleted_at IS NULL), поэтому удалённые
//! сообщения не возвращаются даже если индекс не обновили.

use common::{auth_interceptor, escape_like, load_service_token};
use dotenv::dotenv;
use sqlx::postgres::PgPoolOptions;
use sqlx::Row;
use std::env;
use tonic::{transport::Server, Request, Response, Status};
use tonic_health::server::health_reporter;
use tracing::{error, info};

pub mod search {
    tonic::include_proto!("search");
}
use search::search_service_server::{SearchService, SearchServiceServer};
use search::{
    DirectMessageResult, IndexMessageRequest, IndexMessageResponse, SearchDirectMessagesRequest,
    SearchDirectMessagesResponse, SearchMessagesRequest, SearchMessagesResponse, SearchResult,
};

/// Максимальная длина поискового запроса в символах.
const MAX_QUERY_CHARS: usize = 200;

const TS_FORMAT: &str = r#"YYYY-MM-DD"T"HH24:MI:SS"Z""#;

#[derive(Debug, Clone)]
pub struct MySearchService {
    pool: sqlx::PgPool,
}

/// Пустая строка — нет фильтра. Не число — ошибка, а не молчаливый пропуск фильтра.
fn parse_optional_id(raw: &str, field: &str) -> Result<Option<i64>, Status> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    trimmed
        .parse::<i64>()
        .map(Some)
        .map_err(|_| Status::invalid_argument(format!("{} must be a numeric id", field)))
}

fn validate_query(raw: &str) -> Result<&str, Status> {
    let query = raw.trim();
    if query.chars().count() > MAX_QUERY_CHARS {
        return Err(Status::invalid_argument(format!(
            "query must be at most {} characters",
            MAX_QUERY_CHARS
        )));
    }
    Ok(query)
}

async fn init_schema(pool: &sqlx::PgPool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS message_search_index (
            message_id BIGINT PRIMARY KEY,
            channel_id BIGINT NOT NULL,
            guild_id BIGINT NOT NULL DEFAULT 0,
            author_id BIGINT NOT NULL,
            content TEXT NOT NULL,
            created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
            indexed_at TIMESTAMPTZ NOT NULL DEFAULT now()
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS message_search_index_channel_idx
         ON message_search_index (channel_id, created_at DESC)",
    )
    .execute(pool)
    .await?;
    Ok(())
}

#[tonic::async_trait]
impl SearchService for MySearchService {
    async fn search_messages(
        &self,
        request: Request<SearchMessagesRequest>,
    ) -> Result<Response<SearchMessagesResponse>, Status> {
        let req = request.into_inner();
        let query = validate_query(&req.query)?;
        if query.is_empty() {
            return Ok(Response::new(SearchMessagesResponse {
                results: vec![],
                total_hits: 0,
            }));
        }

        let channel_id = parse_optional_id(&req.channel_id, "channel_id")?;
        let guild_id = parse_optional_id(&req.guild_id, "guild_id")?;
        let author_id = parse_optional_id(&req.author_id, "author_id")?;
        let limit = (if req.limit <= 0 { 20 } else { req.limit.min(100) }) as i64;
        let offset = req.offset.max(0) as i64;
        let pattern = format!("%{}%", escape_like(query));

        let rows = sqlx::query(&format!(
            "SELECT i.message_id, i.content, i.author_id, i.channel_id,
                    to_char(i.created_at AT TIME ZONE 'UTC', '{ts}') AS created_at,
                    COUNT(*) OVER() AS total
             FROM message_search_index i
             JOIN messages m ON m.id = i.message_id AND m.deleted_at IS NULL
             WHERE i.content ILIKE $1 ESCAPE '\\'
               AND ($2::bigint IS NULL OR i.channel_id = $2)
               AND ($3::bigint IS NULL OR i.guild_id = $3)
               AND ($4::bigint IS NULL OR i.author_id = $4)
             ORDER BY i.created_at DESC
             LIMIT $5 OFFSET $6",
            ts = TS_FORMAT
        ))
        .bind(&pattern)
        .bind(channel_id)
        .bind(guild_id)
        .bind(author_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| {
            error!("[SearchService] search failed: {}", e);
            Status::internal("search failed")
        })?;

        // COUNT(*) OVER() даёт общее число совпадений; при пустой странице total = 0.
        let total_hits: i64 = rows.first().map(|r| r.get::<i64, _>("total")).unwrap_or(0);
        let results = rows
            .iter()
            .map(|r| SearchResult {
                message_id: r.get::<i64, _>("message_id") as u64,
                content: r.get("content"),
                author_id: r.get::<i64, _>("author_id") as u64,
                channel_id: r.get::<i64, _>("channel_id").to_string(),
                score: 0.0,
                created_at: r.get("created_at"),
            })
            .collect();

        Ok(Response::new(SearchMessagesResponse { results, total_hits }))
    }

    async fn index_message(
        &self,
        request: Request<IndexMessageRequest>,
    ) -> Result<Response<IndexMessageResponse>, Status> {
        let req = request.into_inner();
        if req.message_id == 0 {
            return Err(Status::invalid_argument("message_id is required"));
        }
        let channel_id = parse_optional_id(&req.channel_id, "channel_id")?
            .ok_or_else(|| Status::invalid_argument("channel_id is required"))?;
        let guild_id = parse_optional_id(&req.guild_id, "guild_id")?.unwrap_or(0);
        let created_at = chrono::DateTime::parse_from_rfc3339(&req.created_at)
            .map(|d| d.with_timezone(&chrono::Utc))
            .unwrap_or_else(|_| chrono::Utc::now());

        // Повторная индексация того же сообщения (правка) обновляет текст.
        sqlx::query(
            "INSERT INTO message_search_index
                (message_id, channel_id, guild_id, author_id, content, created_at)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (message_id) DO UPDATE
                SET content = EXCLUDED.content, indexed_at = now()",
        )
        .bind(req.message_id as i64)
        .bind(channel_id)
        .bind(guild_id)
        .bind(req.author_id as i64)
        .bind(&req.content)
        .bind(created_at)
        .execute(&self.pool)
        .await
        .map_err(|e| {
            error!("[SearchService] index failed: {}", e);
            Status::internal("index failed")
        })?;

        Ok(Response::new(IndexMessageResponse { success: true }))
    }

    async fn search_direct_messages(
        &self,
        request: Request<SearchDirectMessagesRequest>,
    ) -> Result<Response<SearchDirectMessagesResponse>, Status> {
        let req = request.into_inner();
        if req.user_id == 0 {
            return Err(Status::invalid_argument("user_id is required"));
        }
        let query = validate_query(&req.query)?;
        if query.is_empty() {
            return Ok(Response::new(SearchDirectMessagesResponse { messages: vec![] }));
        }

        let uid = req.user_id as i64;
        let peer: Option<i64> = if req.peer_id == 0 {
            None
        } else {
            Some(req.peer_id as i64)
        };
        let limit = (if req.limit <= 0 { 50 } else { req.limit.min(100) }) as i64;
        let pattern = format!("%{}%", escape_like(query));

        // Совпадает с прежним REST-поведением: только сообщения, где пользователь
        // отправитель или получатель, без удалённых, новые сверху.
        let rows = sqlx::query(&format!(
            "SELECT id, sender_id, receiver_id, content,
                    to_char(created_at AT TIME ZONE 'UTC', '{ts}') AS created_at
             FROM direct_messages
             WHERE deleted_at IS NULL
               AND content ILIKE $1 ESCAPE '\\'
               AND (
                    ($2::bigint IS NULL AND (sender_id = $3 OR receiver_id = $3))
                 OR ($2::bigint IS NOT NULL AND (
                        (sender_id = $3 AND receiver_id = $2)
                     OR (sender_id = $2 AND receiver_id = $3)))
               )
             ORDER BY created_at DESC
             LIMIT $4",
            ts = TS_FORMAT
        ))
        .bind(&pattern)
        .bind(peer)
        .bind(uid)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| {
            error!("[SearchService] DM search failed: {}", e);
            Status::internal("search failed")
        })?;

        let messages = rows
            .iter()
            .map(|r| DirectMessageResult {
                id: r.get::<i64, _>("id") as u64,
                sender_id: r.get::<i64, _>("sender_id") as u64,
                receiver_id: r.get::<i64, _>("receiver_id") as u64,
                content: r.get("content"),
                created_at: r.get("created_at"),
            })
            .collect();

        Ok(Response::new(SearchDirectMessagesResponse { messages }))
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt::init();
    dotenv().ok();

    let token = load_service_token()?;
    let database_url =
        env::var("DATABASE_URL").expect("DATABASE_URL environment variable must be set");
    let max_connections: u32 = env::var("DB_MAX_CONNECTIONS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10);

    let pool = PgPoolOptions::new()
        .max_connections(max_connections)
        .connect(&database_url)
        .await?;
    init_schema(&pool).await?;

    let (mut health_reporter, health_service) = health_reporter();
    health_reporter
        .set_serving::<SearchServiceServer<MySearchService>>()
        .await;

    let addr: std::net::SocketAddr = env::var("SEARCH_GRPC_ADDR")
        .unwrap_or_else(|_| "0.0.0.0:50052".to_string())
        .parse()?;
    info!("[SearchService] Listening on {}", addr);

    let service = MySearchService { pool };
    Server::builder()
        .add_service(health_service)
        .add_service(SearchServiceServer::with_interceptor(
            service,
            auth_interceptor(token),
        ))
        .serve_with_shutdown(addr, async {
            tokio::signal::ctrl_c().await.ok();
            info!("[SearchService] Shutting down");
        })
        .await?;

    Ok(())
}

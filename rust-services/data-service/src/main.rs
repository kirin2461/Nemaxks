//! Data service: потоковый экспорт истории канала и агрегированная статистика.
//!
//! Права доступа проверяет backend до вызова. Сервис читает данные пачками
//! (keyset-пагинация по id), поэтому память не растёт с размером канала.

use common::{auth_interceptor, load_service_token};
use dotenv::dotenv;
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Row};
use std::env;
use tokio::sync::mpsc::Sender;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{transport::Server, Request, Response, Status};
use tonic_health::server::health_reporter;
use tracing::{error, info};

pub mod export {
    tonic::include_proto!("export");
}
pub mod stats {
    tonic::include_proto!("stats");
}
use export::export_service_server::{ExportService, ExportServiceServer};
use export::{ExportChannelRequest, ExportChunk};
use stats::stats_service_server::{StatsService, StatsServiceServer};
use stats::{GetPlatformStatsRequest, PlatformStats};

/// Сколько сообщений читаем за один запрос к БД.
const EXPORT_BATCH: i64 = 500;
/// Примерный размер одного чанка, который уходит клиенту.
const CHUNK_TARGET_BYTES: usize = 256 * 1024;
const TS_FORMAT: &str = r#"YYYY-MM-DD"T"HH24:MI:SS"Z""#;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

#[derive(Debug, Clone)]
pub struct MyDataService {
    pool: PgPool,
}

/// Экранирование для CSV по RFC 4180: кавычки, если есть разделители или переносы.
fn csv_field(value: &str) -> String {
    if value.chars().any(|c| matches!(c, ',' | '"' | '\n' | '\r')) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

/// Отправляет накопленный буфер клиенту. Ошибка означает, что клиент отключился.
async fn flush(
    tx: &Sender<Result<ExportChunk, Status>>,
    buf: &mut Vec<u8>,
    total: i64,
) -> Result<(), BoxError> {
    let data = std::mem::take(buf);
    tx.send(Ok(ExportChunk {
        data,
        message_count: total,
    }))
    .await
    .map_err(|_| BoxError::from("client disconnected"))
}

async fn run_export(
    pool: &PgPool,
    channel_id: i64,
    csv: bool,
    tx: &Sender<Result<ExportChunk, Status>>,
) -> Result<(), BoxError> {
    let mut buf: Vec<u8> = Vec::with_capacity(CHUNK_TARGET_BYTES);
    let mut total: i64 = 0;
    let mut last_id: i64 = 0;
    let mut first_json_item = true;

    if csv {
        buf.extend_from_slice(b"ID,Author,Content,Date\n");
    } else {
        buf.push(b'[');
    }

    loop {
        let rows = sqlx::query(&format!(
            "SELECT m.id, m.author_id, m.channel_id, m.content, m.type, m.edited,
                    COALESCE(u.username, '') AS username,
                    to_char(m.created_at AT TIME ZONE 'UTC', '{ts}') AS created_at
             FROM messages m
             LEFT JOIN users u ON u.id = m.author_id
             WHERE m.channel_id = $1 AND m.deleted_at IS NULL AND m.id > $2
             ORDER BY m.id ASC
             LIMIT $3",
            ts = TS_FORMAT
        ))
        .bind(channel_id)
        .bind(last_id)
        .bind(EXPORT_BATCH)
        .fetch_all(pool)
        .await?;

        if rows.is_empty() {
            break;
        }

        for row in &rows {
            let id: i64 = row.get("id");
            last_id = id;
            total += 1;
            let content: String = row.get("content");
            let username: String = row.get("username");
            let created_at: String = row.get("created_at");

            if csv {
                let line = format!(
                    "{},{},{},{}\n",
                    id,
                    csv_field(&username),
                    csv_field(&content),
                    created_at
                );
                buf.extend_from_slice(line.as_bytes());
            } else {
                if !first_json_item {
                    buf.push(b',');
                }
                first_json_item = false;
                let obj = serde_json::json!({
                    "id": id,
                    "channel_id": row.get::<i64, _>("channel_id"),
                    "author_id": row.get::<i64, _>("author_id"),
                    "username": username,
                    "content": content,
                    "type": row.get::<String, _>("type"),
                    "edited": row.get::<bool, _>("edited"),
                    "created_at": created_at,
                });
                buf.extend_from_slice(obj.to_string().as_bytes());
            }

            if buf.len() >= CHUNK_TARGET_BYTES {
                flush(tx, &mut buf, total).await?;
            }
        }

        if (rows.len() as i64) < EXPORT_BATCH {
            break;
        }
    }

    if !csv {
        buf.push(b']');
    }
    flush(tx, &mut buf, total).await?;
    info!("[DataService] Exported {} messages from channel {}", total, channel_id);
    Ok(())
}

async fn count(pool: &PgPool, sql: &'static str) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar::<_, i64>(sql).fetch_one(pool).await
}

#[tonic::async_trait]
impl ExportService for MyDataService {
    type ExportChannelStream = ReceiverStream<Result<ExportChunk, Status>>;

    async fn export_channel(
        &self,
        request: Request<ExportChannelRequest>,
    ) -> Result<Response<Self::ExportChannelStream>, Status> {
        let req = request.into_inner();
        let csv = match req.format.as_str() {
            "csv" => true,
            "json" => false,
            _ => return Err(Status::invalid_argument("format must be json or csv")),
        };
        if req.channel_id == 0 {
            return Err(Status::invalid_argument("channel_id is required"));
        }

        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let pool = self.pool.clone();
        let channel_id = req.channel_id as i64;
        tokio::spawn(async move {
            if let Err(e) = run_export(&pool, channel_id, csv, &tx).await {
                error!("[DataService] export failed: {}", e);
                let _ = tx.send(Err(Status::internal("export failed"))).await;
            }
        });

        Ok(Response::new(ReceiverStream::new(rx)))
    }
}

#[tonic::async_trait]
impl StatsService for MyDataService {
    async fn get_platform_stats(
        &self,
        _request: Request<GetPlatformStatsRequest>,
    ) -> Result<Response<PlatformStats>, Status> {
        let p = &self.pool;
        // «Сегодня» = полночь UTC, как time.Now().Truncate(24h) в прежнем коде.

        let fetch = async {
            tokio::try_join!(
                count(p, "SELECT COUNT(*) FROM users"),
                count(p, "SELECT COUNT(*) FROM posts"),
                count(p, "SELECT COUNT(*) FROM direct_messages WHERE deleted_at IS NULL"),
                count(p, "SELECT COUNT(*) FROM messages WHERE deleted_at IS NULL"),
                count(p, "SELECT COUNT(*) FROM guilds"),
                count(p, "SELECT COUNT(*) FROM channels"),
                count(p, "SELECT COUNT(*) FROM stories"),
                count(p, "SELECT COUNT(*) FROM user_presences WHERE status = 'online' AND updated_at > now() - interval '5 minutes'"),
                count(p, "SELECT COUNT(*) FROM bans"),
                count(p, "SELECT COUNT(*) FROM abuse_reports WHERE status = 'pending'"),
                count(p, "SELECT COUNT(*) FROM direct_messages WHERE deleted_at IS NULL AND created_at >= (now() AT TIME ZONE 'UTC')::date::timestamp AT TIME ZONE 'UTC'"),
                count(p, "SELECT COUNT(*) FROM users WHERE created_at >= (now() AT TIME ZONE 'UTC')::date::timestamp AT TIME ZONE 'UTC'"),
                count(p, "SELECT COUNT(*) FROM user_sessions WHERE is_active = true AND expires_at > now()"),
            )
        };

        let (users, posts, dms, channel_msgs, guilds, channels, stories, online, bans, reports, today_msgs, today_users, sessions) =
            fetch.await.map_err(|e| {
                error!("[DataService] stats query failed: {}", e);
                Status::internal("stats query failed")
            })?;

        Ok(Response::new(PlatformStats {
            users,
            posts,
            direct_messages: dms,
            channel_messages: channel_msgs,
            guilds,
            channels,
            stories,
            online_users: online,
            active_bans: bans,
            pending_reports: reports,
            today_messages: today_msgs,
            today_new_users: today_users,
            active_sessions: sessions,
        }))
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

    let (mut health_reporter, health_service) = health_reporter();
    health_reporter
        .set_serving::<ExportServiceServer<MyDataService>>()
        .await;
    health_reporter
        .set_serving::<StatsServiceServer<MyDataService>>()
        .await;

    let addr: std::net::SocketAddr = env::var("DATA_GRPC_ADDR")
        .unwrap_or_else(|_| "0.0.0.0:50053".to_string())
        .parse()?;
    info!("[DataService] Listening on {}", addr);

    let service = MyDataService { pool };
    Server::builder()
        .add_service(health_service)
        .add_service(ExportServiceServer::with_interceptor(
            service.clone(),
            auth_interceptor(token.clone()),
        ))
        .add_service(StatsServiceServer::with_interceptor(
            service,
            auth_interceptor(token),
        ))
        .serve_with_shutdown(addr, async {
            tokio::signal::ctrl_c().await.ok();
            info!("[DataService] Shutting down");
        })
        .await?;

    Ok(())
}

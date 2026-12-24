//! Limits of one WebSocket: how large a message may be and how many
//! subscriptions it may hold. Without them a single message kept a runtime
//! thread busy long enough for the whole API to stop answering.
//!
//! `TEST_DATABASE_URL` and `TEST_REDIS_URL` point at existing servers.

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use common::TestDatabase;
use spooled_backend::api::{router, AppState};
use spooled_backend::cache::RedisCache;
use spooled_backend::config::{RedisSettings, Settings};
use spooled_backend::db::Database;
use spooled_backend::observability::Metrics;

struct Socket {
    tcp: TcpStream,
    seen: String,
}

impl Socket {
    async fn open(addr: SocketAddr, key: &str) -> Self {
        let mut tcp = TcpStream::connect(addr).await.unwrap();
        let request = format!(
            "GET /api/v1/ws HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\
             Authorization: Bearer {key}\r\n\r\n"
        );
        tcp.write_all(request.as_bytes()).await.unwrap();
        let mut socket = Self {
            tcp,
            seen: String::new(),
        };
        assert!(
            socket.wait_for("101 Switching Protocols").await,
            "{}",
            socket.seen
        );
        socket
    }

    /// One text frame, masked with zeros. A server that has already hung up
    /// is not an error here: the caller looks at what it answered.
    async fn send(&mut self, text: &str) {
        let mut frame = vec![0x81];
        match text.len() {
            n if n < 126 => frame.push(0x80 | n as u8),
            n if n <= 0xffff => {
                frame.push(0x80 | 126);
                frame.extend((n as u16).to_be_bytes());
            }
            n => {
                frame.push(0x80 | 127);
                frame.extend((n as u64).to_be_bytes());
            }
        }
        frame.extend([0; 4]);
        frame.extend(text.as_bytes());
        let _ = self.tcp.write_all(&frame).await;
    }

    async fn read_some(&mut self) -> bool {
        let mut chunk = [0u8; 8192];
        match tokio::time::timeout(Duration::from_secs(10), self.tcp.read(&mut chunk)).await {
            Ok(Ok(n)) if n > 0 => {
                self.seen.push_str(&String::from_utf8_lossy(&chunk[..n]));
                true
            }
            _ => false,
        }
    }

    async fn wait_for(&mut self, text: &str) -> bool {
        while !self.seen.contains(text) {
            if !self.read_some().await {
                return false;
            }
        }
        true
    }

    /// True once the server has ended the connection.
    async fn ended(&mut self) -> bool {
        let mut chunk = [0u8; 8192];
        loop {
            match tokio::time::timeout(Duration::from_secs(10), self.tcp.read(&mut chunk)).await {
                Ok(Ok(0)) | Ok(Err(_)) => return true,
                Ok(Ok(_)) => continue,
                Err(_) => return false,
            }
        }
    }
}

async fn start() -> (TestDatabase, common::TestRedis, SocketAddr, String) {
    let db = TestDatabase::new().await;
    let redis = common::TestRedis::new().await;
    let org_id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO organizations (id, name, slug, plan_tier, settings, created_at, updated_at) \
         VALUES ($1, 'limits', $1, 'free', '{}'::JSONB, NOW(), NOW())",
    )
    .bind(&org_id)
    .execute(db.pool())
    .await
    .expect("seed organization");
    let key = format!("sp_test_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(
        "INSERT INTO api_keys (id, organization_id, key_hash, key_prefix, lookup_hash, name, queues, is_active, created_at) \
         VALUES ($1, $2, $3, $4, $5, 'limits', ARRAY[]::TEXT[], TRUE, NOW())",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(&org_id)
    .bind(bcrypt::hash(&key, 4).expect("hash key"))
    .bind(key.chars().take(8).collect::<String>())
    .bind(spooled_backend::models::api_key_lookup_hash(&key))
    .execute(db.pool())
    .await
    .expect("seed key");

    let cache = RedisCache::connect(&RedisSettings {
        url: redis.url.clone(),
        pool_size: 4,
    })
    .await
    .expect("connect redis");
    let app = router(AppState::new(
        Database::from_pool(Arc::clone(&db.pool)),
        Some(cache),
        Metrics::new(),
        Settings::load_for_testing(),
    ));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    (db, redis, addr, key)
}

fn subscribe(range: std::ops::Range<usize>) -> String {
    let queues: Vec<String> = range.map(|n| format!("q{n}")).collect();
    serde_json::json!({ "cmd": "Subscribe", "queues": queues }).to_string()
}

#[tokio::test]
async fn an_oversized_message_ends_the_connection_and_nothing_else() {
    let (_db, _redis, addr, key) = start().await;
    let mut socket = Socket::open(addr, &key).await;
    let message = subscribe(0..20_000);
    assert!(message.len() > 64 * 1024);
    socket.send(&message).await;
    assert!(socket.ended().await, "the server must refuse the message");

    let mut next = Socket::open(addr, &key).await;
    next.seen.clear();
    next.send(r#"{"cmd":"Ping"}"#).await;
    assert!(next.wait_for("\"Ping\"").await, "{}", next.seen);
}

#[tokio::test]
async fn subscriptions_over_the_limit_are_refused_and_the_socket_stays_open() {
    let (_db, _redis, addr, key) = start().await;
    let mut socket = Socket::open(addr, &key).await;
    socket.send(&subscribe(0..1000)).await;
    // The same names again add nothing and are no error.
    socket.send(&subscribe(0..1000)).await;
    socket.send(r#"{"cmd":"Ping"}"#).await;
    assert!(socket.wait_for("\"Ping\"").await, "{}", socket.seen);
    assert!(
        !socket.seen.contains("Too many subscriptions"),
        "{}",
        socket.seen
    );

    socket.send(&subscribe(1000..1001)).await;
    assert!(
        socket.wait_for("Too many subscriptions").await,
        "{}",
        socket.seen
    );
    socket.seen.clear();
    socket.send(r#"{"cmd":"Ping"}"#).await;
    assert!(socket.wait_for("\"Ping\"").await, "{}", socket.seen);
}

use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{
    AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf,
};

/// A client speaking raw JSON-RPC (newline-delimited), so the test
/// controls request IDs and cancellations exactly.
pub(super) struct RawClient {
    timeout: Duration,
    writer: WriteHalf<DuplexStream>,
    lines: Lines<BufReader<ReadHalf<DuplexStream>>>,
    /// Every message the server sent, in order.
    pub(super) seen: Vec<Value>,
}

impl RawClient {
    pub(super) async fn connect(io: DuplexStream, timeout: Duration) -> Self {
        let (reader, writer) = tokio::io::split(io);
        let mut client = Self {
            timeout,
            writer,
            lines: BufReader::new(reader).lines(),
            seen: Vec::new(),
        };
        client
            .send(json!({
                "jsonrpc": "2.0",
                "id": 0,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": { "name": "synthetic-client", "version": "0.0.0" },
                },
            }))
            .await;
        assert!(client.answer(0).await.get("result").is_some());
        client
            .send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
            .await;
        client
    }

    pub(super) async fn send(&mut self, message: Value) {
        self.writer
            .write_all(format!("{message}\n").as_bytes())
            .await
            .unwrap();
        self.writer.flush().await.unwrap();
    }

    pub(super) async fn cancel(&mut self, id: i64) {
        self.send(json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": id, "reason": "synthetic cancellation" },
        }))
        .await;
    }

    /// Reads messages until the answer to request `id`.
    pub(super) async fn answer(&mut self, id: i64) -> Value {
        self.until("the server answers in time", |m| {
            m["id"] == id && m.get("method").is_none()
        })
        .await
    }

    pub(super) async fn read_message(&mut self, timeout_message: &str) -> Value {
        let line = tokio::time::timeout(self.timeout, self.lines.next_line())
            .await
            .expect(timeout_message)
            .unwrap()
            .expect("the server is still connected");
        let message: Value = serde_json::from_str(&line).unwrap();
        self.seen.push(message.clone());
        message
    }

    /// Reads messages until one `wanted` accepts, and returns it.
    pub(super) async fn until(
        &mut self,
        timeout_message: &str,
        wanted: impl Fn(&Value) -> bool,
    ) -> Value {
        loop {
            let message = self.read_message(timeout_message).await;
            if wanted(&message) {
                return message;
            }
        }
    }
}

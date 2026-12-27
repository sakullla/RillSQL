//! 导航只读层级概要；远端对象按展开的种类分页，慢连接不阻挡其它连接。

use std::sync::{Arc, Mutex, Weak};
use std::collections::HashMap;
use std::time::Duration;
use futures::{stream, StreamExt};
use crate::catalog::hierarchy::NavConnection;
use crate::catalog::model::ConnStatus;
use crate::catalog::read::{read_catalog_outline, read_catalog_session};
use crate::connections::{Service, SessionCondition};

/// 全局最多四个读取，每条连接最多两个；先等连接名额，避免慢连接占满全局队列。
pub struct MetadataGate {
    global: Arc<tokio::sync::Semaphore>,
    connections: Mutex<HashMap<String, Weak<tokio::sync::Semaphore>>>,
}

impl MetadataGate {
    pub fn new() -> Self {
        Self { global: Arc::new(tokio::sync::Semaphore::new(4)), connections: Mutex::new(HashMap::new()) }
    }

    fn connection(&self, id: &str) -> Arc<tokio::sync::Semaphore> {
        let mut connections = self.connections.lock().expect("metadata gates");
        connections.retain(|_, gate| gate.strong_count() > 0);
        if let Some(gate) = connections.get(id).and_then(Weak::upgrade) { return gate; }
        let gate = Arc::new(tokio::sync::Semaphore::new(2));
        connections.insert(id.to_owned(), Arc::downgrade(&gate));
        gate
    }
}

impl Default for MetadataGate {
    fn default() -> Self { Self::new() }
}

pub const METADATA_TIMEOUT: Duration = Duration::from_secs(30);
pub const METADATA_TIMEOUT_MESSAGE: &str = "catalog.tree.readTimeout";

/// 包括等待会话连接的时间；调用方的并发队列在这段超时之外。
pub async fn metadata_read<T>(read: impl std::future::Future<Output = T>) -> Result<T, String> {
    metadata_read_with_timeout(METADATA_TIMEOUT, read).await
}

async fn metadata_read_with_timeout<T>(timeout: Duration, read: impl std::future::Future<Output = T>) -> Result<T, String> {
    tokio::time::timeout(timeout, read).await.map_err(|_| METADATA_TIMEOUT_MESSAGE.to_owned())
}

pub enum NavigationEvent {
    Started(Vec<NavConnection>),
    Connection(NavConnection),
    Finished(Vec<String>),
    Failed(String),
}

pub async fn stream_navigation(service: &Service, page: usize, connection_id: Option<&str>, gate: Arc<MetadataGate>, sender: tokio::sync::mpsc::Sender<NavigationEvent>) {
    let saved = match metadata_read(service.list()).await {
        Ok(Ok(saved)) => saved,
        Ok(Err(error)) | Err(error) => { let _ = sender.send(NavigationEvent::Failed(error)).await; return; }
    };
    let saved: Vec<_> = saved.into_iter().filter(|record| connection_id.is_none_or(|id| id == record.saved.id)).collect();
    let ids = saved.iter().map(|record| record.saved.id.clone()).collect();
    let roots = saved.iter().map(|record| {
        let status = match service.session_condition(&record.saved.id) {
            Some(SessionCondition::Connected) => ConnStatus::Connected,
            Some(SessionCondition::Lost { .. }) => ConnStatus::Lost,
            None => ConnStatus::Disconnected,
        };
        let mut root = NavConnection::new(record.saved.id.clone(), record.saved.name.clone(), record.saved.engine, status);
        root.default_database = record.saved.database.clone();
        root.outline_only = crate::adapters::adapter(record.saved.engine).capabilities().outline_navigation;
        root
    }).collect();
    if sender.send(NavigationEvent::Started(roots)).await.is_err() { return; }
    let reads = stream::iter(saved).map(|record| { let gate = Arc::clone(&gate); async move {
        let engine = record.saved.engine;
        let condition = service.session_condition(&record.saved.id);
        let (status, error) = match condition {
            Some(SessionCondition::Lost { reason }) => (ConnStatus::Lost, reason),
            Some(SessionCondition::Connected) => (ConnStatus::Connected, None),
            None => (ConnStatus::Disconnected, None),
        };
        let mut connection = NavConnection::new(record.saved.id.clone(), record.saved.name, engine, status);
        connection.error = error;
        connection.default_database = record.saved.database;
        connection.outline_only = crate::adapters::adapter(engine).capabilities().outline_navigation;
        if let Some(session) = service.catalog_session(&record.saved.id) {
            let result = limited_metadata(gate, &record.saved.id, async {
                if connection.outline_only { read_catalog_outline(engine, &session).await }
                else { read_catalog_session(engine, &session, page, &[]).await }
            }).await;
            match result {
                Ok(body) => { connection.error = body.error.or(connection.error); connection.databases = body.databases; }
                Err(error) => connection.error = Some(error),
            }
        }
        connection
    }});
    publish_connections(reads, &sender).await;
    let _ = sender.send(NavigationEvent::Finished(ids)).await;
}

async fn publish_connections<S, F>(reads: S, sender: &tokio::sync::mpsc::Sender<NavigationEvent>)
where S: futures::Stream<Item = F>, F: std::future::Future<Output = NavConnection> {
    let reads = reads.buffer_unordered(4);
    futures::pin_mut!(reads);
    loop {
        tokio::select! {
            _ = sender.closed() => return,
            connection = reads.next() => match connection {
                Some(connection) => if sender.send(NavigationEvent::Connection(connection)).await.is_err() { return; },
                None => return,
            }
        }
    }
}

/// 兼容需要完整返回值的只读调用；GUI 使用流式入口逐条呈现。
pub async fn read_navigation(service: &Service, page: usize, connection_id: Option<&str>) -> Result<Vec<NavConnection>, String> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let producer = stream_navigation(service, page, connection_id, Arc::new(MetadataGate::new()), tx);
    let consumer = async {
        let mut connections = Vec::new();
        while let Some(event) = rx.recv().await {
            match event {
                NavigationEvent::Started(_) => {},
                NavigationEvent::Connection(connection) => connections.push(connection),
                NavigationEvent::Failed(error) => return Err(error),
                NavigationEvent::Finished(ids) => {
                    let order: std::collections::HashMap<_, _> = ids.into_iter().enumerate().map(|(index, id)| (id, index)).collect();
                    connections.sort_by_key(|connection| order.get(&connection.id).copied().unwrap_or(usize::MAX));
                    break;
                }
            }
        }
        Ok(connections)
    };
    let (_, result) = tokio::join!(producer, consumer);
    result
}

/// 节点读取限流：排队不占用数据库连接，拿到名额后才开始计算读取超时。
pub async fn limited_metadata<T>(gate: Arc<MetadataGate>, connection: &str, read: impl std::future::Future<Output = T>) -> Result<T, String> {
    let connection = gate.connection(connection);
    let _connection = connection.acquire().await.map_err(|_| "目录读取已停止".to_owned())?;
    let _permit = gate.global.acquire().await.map_err(|_| "目录读取已停止".to_owned())?;
    metadata_read(read).await
}

//! A relay in front of the test Postgres, on a Unix socket of its own. Once a client sends a
//! message that holds the text a test names, the relay passes no more bytes either way on that
//! connection: a database that stalls in the middle of a session, at a statement the test picks.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use uuid::Uuid;

use super::TestDb;

/// How many bytes the relay moves at a time.
const BUFFER_BYTES: usize = 16 * 1024;
/// How many hex digits of a random id name the relay's directory. A Unix socket path holds about
/// 100 bytes, and the system's temporary directory takes half of them.
const DIRECTORY_ID_DIGITS: usize = 12;

pub struct DbRelay {
    dir: PathBuf,
}

impl DbRelay {
    /// Starts a relay to `db`'s server that stalls each connection at the first client message
    /// holding `stall_at`.
    pub async fn start(db: &TestDb, stall_at: &'static [u8]) -> Self {
        let (server_dir, port) = db.server_socket();
        let socket = format!(".s.PGSQL.{port}");
        let server = server_dir.join(&socket);
        let id = Uuid::now_v7().simple().to_string();
        let dir =
            std::env::temp_dir().join(format!("hr-{}", &id[id.len() - DIRECTORY_ID_DIGITS..]));
        std::fs::create_dir_all(&dir).expect("the relay's directory");
        let listener = UnixListener::bind(dir.join(&socket)).expect("the relay's socket");
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                tokio::spawn(relay(client, server.clone(), stall_at));
            }
        });
        Self { dir }
    }

    /// The directory of the relay's socket.
    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

impl Drop for DbRelay {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn relay(client: UnixStream, server: PathBuf, stall_at: &'static [u8]) {
    let Ok(upstream) = UnixStream::connect(&server).await else {
        return;
    };
    let stalled = Arc::new(AtomicBool::new(false));
    let (from_client, to_client) = client.into_split();
    let (from_server, to_server) = upstream.into_split();
    tokio::join!(
        pass(from_client, to_server, Some(stall_at), stalled.clone()),
        pass(from_server, to_client, None, stalled),
    );
}

/// Moves bytes from `from` to `to` until either end closes. A chunk that holds `stall_at` stalls
/// the connection: from then on, neither direction passes anything.
async fn pass(
    mut from: OwnedReadHalf,
    mut to: OwnedWriteHalf,
    stall_at: Option<&[u8]>,
    stalled: Arc<AtomicBool>,
) {
    let mut buffer = vec![0; BUFFER_BYTES];
    loop {
        let read = match from.read(&mut buffer).await {
            Ok(0) | Err(_) => {
                let _ = to.shutdown().await;
                return;
            }
            Ok(read) => read,
        };
        let chunk = &buffer[..read];
        if stall_at.is_some_and(|text| chunk.windows(text.len()).any(|window| window == text)) {
            stalled.store(true, Ordering::SeqCst);
        }
        if stalled.load(Ordering::SeqCst) {
            continue;
        }
        if to.write_all(chunk).await.is_err() {
            return;
        }
    }
}

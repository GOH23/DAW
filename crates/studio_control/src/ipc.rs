use super::{Command, home};
use anyhow::{Context, Result, ensure};
use interprocess::local_socket::{
    GenericNamespaced, ListenerOptions,
    tokio::{Stream, prelude::*},
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{mpsc, oneshot},
    task::{JoinHandle, JoinSet},
    time::timeout,
};
use uuid::Uuid;

const REQUEST_BYTES: usize = 128 * 1024;
const REPLY_BYTES: usize = 2 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(5);
const DISCONNECTED: &str = "Откройте DAW и включите управление MCP / CLI";
type Reply = Result<Value, String>;

pub(crate) type Clients = Arc<Mutex<BTreeMap<Uuid, String>>>;

pub struct Call {
    pub client: String,
    pub command: Command,
    pub reply: oneshot::Sender<Reply>,
}

pub struct Remote {
    pub inbox: mpsc::Receiver<Call>,
    clients: Clients,
    worker: JoinHandle<()>,
    address: PathBuf,
    _lock: fs::File,
}

impl Drop for Remote {
    fn drop(&mut self) {
        self.worker.abort();
        let _ = fs::remove_file(&self.address);
    }
}

impl Remote {
    /// Use a fresh OS-local socket and secret per activation. The configuration
    /// snippet never contains either one. Only the GUI owns the control queue.
    pub fn enable() -> Result<Self> {
        Self::bind(home()?.join("run"))
    }

    pub fn clients(&self) -> Vec<String> {
        self.clients.lock().unwrap().values().cloned().collect()
    }

    fn bind(dir: PathBuf) -> Result<Self> {
        fs::create_dir_all(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        }
        let lock = fs::File::create(dir.join("lock"))?;
        lock.try_lock()
            .context("Управление уже включено в другом окне DAW")?;
        let name = format!("daw-{}", Uuid::new_v4());
        let token = Uuid::new_v4().to_string();
        let listener = ListenerOptions::new()
            .name(name.as_str().to_ns_name::<GenericNamespaced>()?)
            .create_tokio()?;
        let address = dir.join("session");
        fs::write(&address, format!("{name}\n{token}"))?;
        let (tx, inbox) = mpsc::channel(16);
        let clients = Clients::default();
        let connected = clients.clone();
        let worker = tokio::spawn(async move {
            // Each authenticated MCP connection lives inside the app. Dropping
            // this JoinSet on revocation cancels the sessions, including idle ones.
            let mut tasks = JoinSet::new();
            loop {
                tokio::select! {
                    _ = tasks.join_next(), if !tasks.is_empty() => {},
                    accepted = listener.accept(), if tasks.len() < 32 => {
                        let Ok(mut conn) = accepted else { break };
                        let (token, queue, clients) = (token.clone(), tx.clone(), connected.clone());
                        tasks.spawn(async move {
                            // Existing CLI frames carry the command. A null command
                            // switches the same authenticated pipe to MCP JSON-RPC.
                            let Ok(Ok((key,command))) = timeout(TIMEOUT,read::<(String,Option<Command>)>(&mut conn,REQUEST_BYTES)).await else {return};
                            if key != token {return}
                            if let Some(command)=command {
                                let result=submit(&queue,"CLI".into(), command).await;
                                let _=timeout(TIMEOUT,write(&mut conn,&result,REPLY_BYTES)).await;
                            } else {
                                let _=super::mcp::host(conn,queue,clients).await;
                            }
                        });
                    }
                }
            }
        });
        Ok(Self {
            inbox,
            clients,
            worker,
            address,
            _lock: lock,
        })
    }
}

pub async fn call(command: Command) -> Result<Value> {
    request(home()?.join("run/session"), command).await
}

pub(crate) async fn submit(queue: &mpsc::Sender<Call>, client: String, command: Command) -> Reply {
    let (reply, result) = oneshot::channel();
    queue
        .try_send(Call {
            client,
            command,
            reply,
        })
        .map_err(|_| "Очередь DAW недоступна".to_owned())?;
    timeout(TIMEOUT, result)
        .await
        .map_err(|_| "DAW не ответила за 5 секунд".to_owned())?
        .map_err(|_| DISCONNECTED.to_owned())?
}

pub(crate) async fn connect(path: PathBuf, command: Option<Command>) -> Result<Stream> {
    let text = tokio::fs::read_to_string(path)
        .await
        .context(DISCONNECTED)?;
    let (name, token) = text.split_once('\n').context(DISCONNECTED)?;
    let mut conn = Stream::connect(name.to_ns_name::<GenericNamespaced>()?)
        .await
        .context(DISCONNECTED)?;
    write(&mut conn, &(token, command), REQUEST_BYTES).await?;
    Ok(conn)
}

async fn request(path: PathBuf, command: Command) -> Result<Value> {
    let exchange = async {
        let mut conn = connect(path, Some(command)).await?;
        let reply: Reply = read(&mut conn, REPLY_BYTES).await?;
        reply.map_err(anyhow::Error::msg)
    };
    timeout(TIMEOUT, exchange)
        .await
        .context("DAW не ответила за 5 секунд")?
}

async fn read<T: DeserializeOwned>(stream: &mut Stream, limit: usize) -> Result<T> {
    let size = stream.read_u32().await? as usize;
    ensure!(size <= limit, "Сообщение DAW слишком большое");
    let mut buffer = vec![0; size];
    stream.read_exact(&mut buffer).await?;
    Ok(serde_json::from_slice(&buffer)?)
}

async fn write(stream: &mut Stream, value: &impl Serialize, limit: usize) -> Result<()> {
    let data = serde_json::to_vec(value)?;
    ensure!(data.len() <= limit, "Сообщение DAW слишком большое");
    stream.write_u32(data.len() as u32).await?;
    stream.write_all(&data).await?;
    stream.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn only_one_window_accepts_calls_and_drop_revokes_access() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("run");
        let mut remote = Remote::bind(dir.clone()).unwrap();
        assert!(Remote::bind(dir.clone()).is_err());
        let addr = dir.join("session");
        let future = tokio::spawn(request(addr.clone(), Command::Status));
        let call = timeout(TIMEOUT, remote.inbox.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(call.command, Command::Status));
        call.reply.send(Ok(json!({"playing":false}))).unwrap();
        assert_eq!(future.await.unwrap().unwrap()["playing"], false);
        drop(remote);
        assert!(request(addr, Command::Play).await.is_err());
    }

    #[tokio::test]
    async fn bad_session_secret_does_not_send_gui_commands() {
        let home = tempfile::tempdir().unwrap();
        let mut remote = Remote::bind(home.path().join("run")).unwrap();
        let mut text = fs::read_to_string(&remote.address).unwrap();
        text.push_str("-wrong");
        fs::write(&remote.address, text).unwrap();
        assert!(
            request(remote.address.clone(), Command::Play)
                .await
                .is_err()
        );
        assert!(remote.inbox.try_recv().is_err());
    }
    #[tokio::test]
    async fn studio_hosts_mcp_and_revokes_open_streams() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let root = tempfile::tempdir().unwrap();
        let mut remote = Remote::bind(root.path().join("run")).unwrap();
        let mut stream = BufReader::new(connect(remote.address.clone(), None).await.unwrap());
        let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"Test CLI","version":"1"}}});
        stream
            .write_all(format!("{init}\n").as_bytes())
            .await
            .unwrap();
        let mut reply = String::new();
        timeout(TIMEOUT, stream.read_line(&mut reply))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&reply).unwrap()["result"]["serverInfo"]["name"],
            "daw"
        );
        let done = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
        let place = json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
            "params":{"name":"daw_place","arguments":{"pattern":1,"bar":3,"beat":2,"tick":240}}});
        stream
            .write_all(format!("{done}\n{place}\n").as_bytes())
            .await
            .unwrap();
        let incoming = timeout(TIMEOUT, remote.inbox.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(remote.clients(), ["Test CLI"]);
        assert_eq!(incoming.client, "Test CLI");
        assert!(matches!(
            incoming.command,
            Command::Place(crate::Place {
                bar: 3,
                beat: Some(2),
                tick: Some(240),
                pattern: Some(1),
                ..
            })
        ));
        incoming.reply.send(Ok(json!({"accepted":true}))).unwrap();
        reply.clear();
        timeout(TIMEOUT, stream.read_line(&mut reply))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&reply).unwrap()["result"]["structuredContent"]["accepted"],
            true
        );
        // An idle MCP session must not block a second terminal.
        let other = tokio::spawn(request(remote.address.clone(), Command::Status));
        let incoming = timeout(TIMEOUT, remote.inbox.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(incoming.client, "CLI");
        incoming.reply.send(Ok(json!({"playing":false}))).unwrap();
        assert_eq!(other.await.unwrap().unwrap()["playing"], false);
        drop(remote);
        let eof = timeout(TIMEOUT, stream.read_u8()).await.unwrap();
        assert!(eof.is_err());
    }
}

use super::{Command, home};
use anyhow::{Context, Result, ensure};
use interprocess::local_socket::{
    GenericNamespaced, ListenerOptions,
    tokio::{Stream, prelude::*},
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{fs, path::PathBuf, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::timeout,
};
use uuid::Uuid;

const TIMEOUT: Duration = Duration::from_secs(5);
const DISCONNECTED: &str = "Откройте DAW и включите управление MCP / CLI";
type Reply = Result<Value, String>;

pub struct Call {
    pub command: Command,
    pub reply: oneshot::Sender<Reply>,
}

pub struct Remote {
    pub inbox: mpsc::Receiver<Call>,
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
        let worker = tokio::spawn(async move {
            while let Ok(mut conn) = listener.accept().await {
                let exchange = async {
                    let (key, command): (String, Command) = read(&mut conn).await?;
                    ensure!(key == token, "Unauthorized");
                    let (reply, result) = oneshot::channel();
                    tx.try_send(Call { command, reply })
                        .map_err(|_| anyhow::anyhow!("Busy"))?;
                    write(&mut conn, &result.await?).await
                };
                let _ = timeout(TIMEOUT, exchange).await;
            }
        });
        Ok(Self {
            inbox,
            worker,
            address,
            _lock: lock,
        })
    }
}

pub async fn call(command: Command) -> Result<Value> {
    request(home()?.join("run/session"), command).await
}

async fn request(path: PathBuf, command: Command) -> Result<Value> {
    let exchange = async {
        let text = tokio::fs::read_to_string(path)
            .await
            .context(DISCONNECTED)?;
        let (name, token) = text.split_once('\n').context(DISCONNECTED)?;
        let mut conn = Stream::connect(name.to_ns_name::<GenericNamespaced>()?)
            .await
            .context(DISCONNECTED)?;
        write(&mut conn, &(token, command)).await?;
        let reply: Reply = read(&mut conn).await?;
        reply.map_err(anyhow::Error::msg)
    };
    timeout(TIMEOUT, exchange)
        .await
        .context("DAW не ответила за 5 секунд")?
}

async fn read<T: DeserializeOwned>(stream: &mut Stream) -> Result<T> {
    let size = stream.read_u32().await? as usize;
    ensure!(size <= 128 * 1024, "Сообщение DAW слишком большое");
    let mut buffer = vec![0; size];
    stream.read_exact(&mut buffer).await?;
    Ok(serde_json::from_slice(&buffer)?)
}

async fn write(stream: &mut Stream, value: &impl Serialize) -> Result<()> {
    let data = serde_json::to_vec(value)?;
    ensure!(data.len() <= 128 * 1024, "Сообщение DAW слишком большое");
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
}

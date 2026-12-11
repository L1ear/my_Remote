use super::*;
use my_remote_net::quic_transport::{QuicHostServer, QuicViewerClient};
use my_remote_proto::file_transfer::PAGE_SIZE;
use std::fs;
use std::path::Path;
use tempfile::TempDir;
use tokio::task::JoinSet;

fn directory_name(dir: &TempDir) -> Result<String> {
    #[cfg(unix)]
    let path = fs::canonicalize(dir.path())?;
    #[cfg(not(unix))]
    let path = dir.path().to_owned();
    Ok(path.to_str().context("test path is not UTF-8")?.to_owned())
}

async fn loopback() -> Result<(Client, tokio::task::JoinHandle<Result<()>>)> {
    let listener = QuicHostServer::bind("127.0.0.1:0".parse()?)?;
    let endpoint = QuicViewerClient::new_pinned(listener.certificate_fingerprint())?;
    let address = listener.local_addr();
    let host = tokio::spawn(async move {
        let conn = listener.accept().await.context("listener closed")?.await?;
        let stop = CancellationToken::new();
        let server = Server::for_test(stop.clone());
        let mut tasks = JoinSet::new();
        loop {
            tokio::select! {
                result = conn.accept_bi() => {
                    let Ok((tx, mut rx)) = result else { break };
                    let handler = server.clone();
                    tasks.spawn(async move {
                        let header: BiStreamHeader = read_framed_msg_limited(&mut rx, 64).await?;
                        ensure!(header == BiStreamHeader::FileTransfer);
                        handler.serve(tx, rx).await
                    });
                }
                Some(result) = tasks.join_next(), if !tasks.is_empty() => { let _ = result?; }
            }
        }
        stop.cancel();
        while let Some(result) = tasks.join_next().await {
            let _ = result?;
        }
        Ok(())
    });
    Ok((Client::new(endpoint.connect(address).await?), host))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lists_pages_and_transfers_files_in_both_directions() -> Result<()> {
    timeout(Duration::from_secs(20), async {
        let local = tempfile::tempdir()?;
        let remote = tempfile::tempdir()?;
        let local_dir = directory_name(&local)?;
        let remote_dir = directory_name(&remote)?;
        let (client, host) = loopback().await?;
        client
            .create_directory(true, remote_dir.clone(), "资料".into())
            .await?;
        for i in 0..PAGE_SIZE {
            fs::write(remote.path().join(format!("{i:04}.txt")), [])?;
        }
        let first = client.list(true, Some(remote_dir.clone()), None).await?;
        assert_eq!(first.entries.len(), PAGE_SIZE);
        assert_eq!(first.entries[0].key.name, "资料");
        let second = client
            .list(true, Some(remote_dir.clone()), first.next)
            .await?;
        assert_eq!(second.entries.len(), 1);
        assert!(second.next.is_none());

        let upload = "本机文件.bin";
        let download = "远端文件.bin";
        let bytes: Vec<u8> = (0..(CHUNK_BYTES * 2 + 43))
            .map(|n| (n % 251) as u8)
            .collect();
        fs::write(local.path().join(upload), &bytes)?;
        fs::write(remote.path().join(download), &bytes)?;
        fs::write(remote.path().join("empty.txt"), [])?;
        for (send, name, destination) in [
            (true, upload, remote.path()),
            (false, download, local.path()),
            (false, "empty.txt", local.path()),
        ] {
            client
                .clone()
                .transfer(
                    send,
                    local_dir.clone(),
                    remote_dir.clone(),
                    name.into(),
                    CancellationToken::new(),
                    TransferProgress::default(),
                )
                .await?;
            let saved = fs::read(destination.join(name))?;
            assert_eq!(
                saved,
                if name == "empty.txt" {
                    &[][..]
                } else {
                    &bytes[..]
                }
            );
        }
        fs::write(local.path().join(upload), b"replacement")?;
        let result = client
            .clone()
            .transfer(
                true,
                local_dir,
                remote_dir,
                upload.into(),
                CancellationToken::new(),
                TransferProgress::default(),
            )
            .await;
        assert!(result.is_err());
        assert_eq!(fs::read(remote.path().join(upload))?, bytes);
        client.0.close(0u32.into(), b"test complete");
        host.await??;
        Ok(())
    })
    .await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pauses_resumes_and_discards_canceled_or_invalid_uploads() -> Result<()> {
    timeout(Duration::from_secs(20), async {
        let local = tempfile::tempdir()?;
        let remote = tempfile::tempdir()?;
        let local_dir = directory_name(&local)?;
        let remote_dir = directory_name(&remote)?;
        let (client, host) = loopback().await?;
        let contents = vec![42; CHUNK_BYTES + 8];
        for (name, do_cancel) in [("paused.bin", false), ("canceled.bin", true)] {
            fs::write(local.path().join(name), &contents)?;
            let cancel = CancellationToken::new();
            let (pause, paused) = watch::channel(true);
            let (progress, mut observed) = tokio::sync::mpsc::unbounded_channel();
            let transfer = tokio::spawn(client.clone().transfer(
                true,
                local_dir.clone(),
                remote_dir.clone(),
                name.into(),
                cancel.clone(),
                TransferProgress::new(paused, move |done, _| {
                    let _ = progress.send(done);
                }),
            ));
            assert_eq!(observed.recv().await, Some(0));
            assert!(observed.try_recv().is_err());
            assert!(!remote.path().join(name).exists());
            if do_cancel {
                cancel.cancel();
                assert!(transfer.await?.is_err());
                wait_for_cleanup(remote.path()).await?;
                assert!(!remote.path().join(name).exists());
            } else {
                pause.send(false)?;
                transfer.await??;
                assert_eq!(fs::read(remote.path().join(name))?, contents);
            }
        }

        let mut extra = RequestStream::open(
            &client.0,
            Request::Upload {
                directory: remote_dir.clone(),
                name: "extra.bin".into(),
                size: 2,
            },
        )
        .await?;
        assert!(matches!(extra.reply().await?, Reply::Ready));
        extra.send.write_all(b"123").await?;
        extra.send.finish()?;
        assert!(extra.reply().await.is_err());
        assert!(!remote.path().join("extra.bin").exists());
        assert!(client
            .create_directory(true, remote_dir, "../escape".into())
            .await
            .is_err());
        wait_for_cleanup(remote.path()).await?;
        client.0.close(0u32.into(), b"test complete");
        host.await??;
        Ok(())
    })
    .await?
}

async fn wait_for_cleanup(path: &Path) -> Result<()> {
    timeout(Duration::from_secs(5), async {
        while fs::read_dir(path)?.any(|entry| {
            entry.is_ok_and(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".lucidesk-transfer-")
            })
        }) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok(())
    })
    .await?
}

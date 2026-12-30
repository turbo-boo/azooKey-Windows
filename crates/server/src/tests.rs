use super::*;
use std::{future::poll_fn, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn reconnect_gets_a_new_identity_and_a_working_reply_channel() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let base = format!("azookey-test-{}", std::process::id());
        let path = shared::pipe::path(&base).unwrap();
        let mut incoming = std::pin::pin!(TonicNamedPipeServer::new(&base).unwrap());
        assert!(TonicNamedPipeServer::new(&base).is_err());
        let mut last_connection = 0;
        for request in ["か", "漢字"] {
            let mut client = shared::pipe::open_client(&path).unwrap();
            let mut server = poll_fn(|cx| incoming.as_mut().poll_next(cx))
                .await
                .unwrap()
                .unwrap();
            let info = server.connect_info();
            assert_ne!(info.connection(), 0);
            assert_ne!(info.connection(), last_connection);
            last_connection = info.connection();
            assert_eq!(info.integrity(), 0);

            client.write_all(request.as_bytes()).await.unwrap();
            let mut received = vec![0; request.len()];
            server.read_exact(&mut received).await.unwrap();
            assert_eq!(received, request.as_bytes());
            assert!(info.integrity() >= shared::pipe::MEDIUM_INTEGRITY);
            server.write_all(b"ok").await.unwrap();
            server.flush().await.unwrap();
            let mut reply = [0; 2];
            client.read_exact(&mut reply).await.unwrap();
            assert_eq!(&reply, b"ok");
            server.shutdown().await.unwrap();
        }
    })
    .await
    .expect("pipe exchange timed out");
}

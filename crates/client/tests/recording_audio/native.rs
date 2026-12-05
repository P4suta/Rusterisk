use rusterisk_client::Error;

const RETAINED_RECORDINGS: usize = 10_000;
const RETAINED_SIGNAL: i16 = 4000;
const SAMPLE_RATE: u32 = 8000;
const SAMPLES_IN_80_MS: usize = 640;

#[tokio::test]
async fn a_restarted_server_lists_ten_thousand_recordings_during_bidirectional_recorded_calls(
) -> Result<(), Error> {
    let root = tempfile::Builder::new()
        .prefix("rusterisk-recording-audio-")
        .tempdir()?;
    let result = exercise(root.path()).await;
    super::native_server::combine(result, root.close().map_err(Error::from))
}

async fn exercise(root: &std::path::Path) -> Result<(), Error> {
    let (port, worker) = rusterisk_server::storage::StorageWorker::start(root.to_owned())
        .await
        .map_err(|e| Error::Io(std::io::Error::other(e)))?;
    let seeded = async {
        let mut seed = port
            .record(
                rusterisk_client::api::ChannelId::try_from("seed".to_owned())?,
                SAMPLE_RATE,
            )
            .await
            .map_err(|e| Error::Io(std::io::Error::other(e)))?;
        let frame = rusterisk_media::Frame::new(&[RETAINED_SIGNAL; SAMPLES_IN_80_MS], SAMPLE_RATE)
            .map_err(std::io::Error::other)?;
        seed.try_write(frame).map_err(std::io::Error::other)?;
        seed.finish()
            .await
            .map_err(|e| Error::Io(std::io::Error::other(e)))
    }
    .await;
    let closed = worker
        .close()
        .await
        .map_err(|e| Error::Io(std::io::Error::other(e)));
    super::native_server::combine(seeded, closed)?;
    let recordings = root.join("recordings");
    let audio = std::fs::read(recordings.join("seed.wav"))?;
    if !super::wave::contains(&audio, RETAINED_SIGNAL)? {
        return Err(Error::Invalid("Seed recording lacks the expected signal"));
    }
    for index in 1..RETAINED_RECORDINGS {
        std::fs::write(recordings.join(format!("retained-{index:04}.wav")), &audio)?;
    }
    super::native_server::run(
        root,
        "recording-audio",
        async |client, session, application, callback, _address| {
            let (finished, mut stop) = tokio::sync::oneshot::channel();
            let calls = async {
                super::recording::compare(client, session, application, callback).await?;
                finished.send(()).map_err(|_| Error::Closed)
            };
            let lists = async {
                loop {
                    let page = client.stored_recordings().await?;
                    if page
                        .iter()
                        .filter(|r| r.name.as_str().starts_with("retained-"))
                        .count()
                        != RETAINED_RECORDINGS - 1
                        || !page
                            .windows(2)
                            .all(|pair| pair[0].name.as_str() < pair[1].name.as_str())
                    {
                        return Err(Error::Invalid(
                            "Stored recording listing is incomplete or unordered",
                        ));
                    }
                    match stop.try_recv() {
                        Ok(()) => return Ok(()),
                        Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
                        Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                            return Err(Error::Closed)
                        }
                    }
                }
            };
            tokio::try_join!(calls, lists).map(|_| ())
        },
    )
    .await
}

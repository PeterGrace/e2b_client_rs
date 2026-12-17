# Filesystem writes can run in spawned tasks

The futures returned by `Filesystem::write` and `Filesystem::write_files`
now implement `Send`. A multithreaded Tokio service can upload files inside
`tokio::spawn`. The octet-stream uploader builds each upload lazily from
its entry index and keeps the configured concurrency limit and result order.

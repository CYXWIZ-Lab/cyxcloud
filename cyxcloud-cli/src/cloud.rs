//! Datasets over the gateway's gRPC services: the same calls the CyxWiz
//! Engine makes (DataStreamClient), so the CLI, the Engine and the web see the
//! same objects (TOFIX177 slice 2, TOFIX164).

use anyhow::{bail, Context, Result};
use cyxcloud_core::sealed_file::{self, Opener, Sealer};
use cyxcloud_core::EncryptionKey;
use cyxcloud_protocol::data::data_service_client::DataServiceClient;
use cyxcloud_protocol::data::StreamDataRequest;
use cyxcloud_protocol::datastream::data_stream_service_client::DataStreamServiceClient;
use cyxcloud_protocol::datastream::{
    upload_file_request, CreateAccessTokenRequest, CreateDatasetRequest, DatasetFileInfo,
    DatasetInfo, DeleteDatasetRequest, GetDatasetInfoRequest, ListDatasetsRequest,
    ListPublicDatasetsRequest, PublicDatasetInfo, UploadFileMetadata, UploadFileRequest,
};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tonic::transport::{Channel, Endpoint};

/// Upload pieces, as the Engine sends them.
pub const UPLOAD_CHUNK: usize = 1024 * 1024;
const MAX_MESSAGE: usize = 64 << 20;

/// A signed-in connection to the gateway's dataset services.
pub struct Cloud {
    channel: Channel,
    bearer: tonic::metadata::MetadataValue<tonic::metadata::Ascii>,
}

impl Cloud {
    /// Connect to the gateway at `grpc_url`; an https:// one is verified
    /// against `ca_cert` when given (the server's private CA), else the
    /// system's roots.
    pub async fn connect(grpc_url: &str, jwt: &str, ca_cert: Option<&Path>) -> Result<Self> {
        let mut endpoint = Endpoint::from_shared(grpc_url.to_string())
            .with_context(|| format!("'{}' is not a gateway address", grpc_url))?
            .connect_timeout(std::time::Duration::from_secs(10));
        if grpc_url.starts_with("https://") {
            let tls = match ca_cert {
                Some(ca) => cyxcloud_core::tls::create_tonic_client_tls(
                    &cyxcloud_core::tls::TlsClientConfig {
                        ca_cert_path: ca.to_path_buf(),
                        client_cert_path: None,
                        client_key_path: None,
                    },
                )
                .map_err(|e| anyhow::anyhow!("{}", e))?,
                None => cyxcloud_core::tls::tonic_client_tls_system_roots(),
            };
            endpoint = endpoint.tls_config(tls)?;
        }
        let channel = endpoint.connect().await.with_context(|| {
            format!(
                "cannot reach the storage gateway at {} (run `cyxcloud doctor`)",
                grpc_url
            )
        })?;
        let bearer = format!("Bearer {}", jwt)
            .parse()
            .context("the saved sign-in is not a valid token: run `cyxcloud login`")?;
        Ok(Self { channel, bearer })
    }

    fn request<T>(&self, inner: T) -> tonic::Request<T> {
        let mut r = tonic::Request::new(inner);
        r.metadata_mut()
            .insert("authorization", self.bearer.clone());
        r
    }

    fn datasets(&self) -> DataStreamServiceClient<Channel> {
        DataStreamServiceClient::new(self.channel.clone())
            .max_decoding_message_size(MAX_MESSAGE)
            .max_encoding_message_size(MAX_MESSAGE)
    }

    pub async fn list(&self, include_shared: bool) -> Result<Vec<DatasetInfo>> {
        let r = self
            .datasets()
            .list_datasets(self.request(ListDatasetsRequest {
                limit: 1000,
                offset: 0,
                include_shared,
                max_trust_level: 4,
            }))
            .await
            .map_err(status_error)?;
        Ok(r.into_inner().datasets)
    }

    pub async fn list_public(&self, filter: Option<String>) -> Result<Vec<PublicDatasetInfo>> {
        let r = self
            .datasets()
            .list_public_datasets(self.request(ListPublicDatasetsRequest {
                name_filter: filter.unwrap_or_default(),
            }))
            .await
            .map_err(status_error)?;
        Ok(r.into_inner().datasets)
    }

    pub async fn info(&self, dataset_id: &str) -> Result<(DatasetInfo, Vec<DatasetFileInfo>)> {
        let r = self
            .datasets()
            .get_dataset_info(self.request(GetDatasetInfoRequest {
                dataset_id: dataset_id.to_string(),
            }))
            .await
            .map_err(status_error)?
            .into_inner();
        let dataset = r
            .dataset
            .context("the gateway answered without the dataset")?;
        Ok((dataset, r.files))
    }

    /// Upload one file, encrypted with `key` first when one is given;
    /// `progress(bytes_sent)` after each piece. Returns the file id.
    pub async fn upload(
        &self,
        path: &Path,
        key: Option<&EncryptionKey>,
        mut progress: impl FnMut(u64),
    ) -> Result<String> {
        let data = tokio::fs::read(path)
            .await
            .with_context(|| format!("cannot read {}", path.display()))?;
        let filename = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .context("the path has no file name")?;
        let (data, content_type) = match key {
            Some(key) => (seal(&data, key)?, SEALED_CONTENT_TYPE),
            None => (data, content_type_for(path)),
        };
        let hash = cyxcloud_core::ContentHash::compute(&data);
        let size = data.len();
        let mut messages = vec![UploadFileRequest {
            request: Some(upload_file_request::Request::Metadata(UploadFileMetadata {
                filename,
                size_bytes: size as i64,
                content_type: content_type.to_string(),
                content_hash: hash.as_bytes().to_vec(),
            })),
        }];
        for piece in data.chunks(UPLOAD_CHUNK) {
            messages.push(UploadFileRequest {
                request: Some(upload_file_request::Request::Chunk(piece.to_vec())),
            });
        }
        drop(data);
        let sent = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let counter = sent.clone();
        let stream = tokio_stream::iter(messages.into_iter().inspect(move |m| {
            if let Some(upload_file_request::Request::Chunk(c)) = &m.request {
                counter.fetch_add(c.len() as u64, std::sync::atomic::Ordering::Relaxed);
            }
        }));
        let mut client = self.datasets();
        let call = client.upload_file(self.request(stream));
        tokio::pin!(call);
        let response = loop {
            tokio::select! {
                r = &mut call => break r,
                _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {
                    progress(sent.load(std::sync::atomic::Ordering::Relaxed));
                }
            }
        };
        progress(size as u64);
        let r = response.map_err(status_error)?.into_inner();
        if !r.success {
            bail!("the gateway refused the upload: {}", r.error);
        }
        Ok(r.file_id)
    }

    pub async fn create(
        &self,
        name: &str,
        description: &str,
        file_ids: Vec<String>,
    ) -> Result<DatasetInfo> {
        let r = self
            .datasets()
            .create_dataset(self.request(CreateDatasetRequest {
                name: name.to_string(),
                description: description.to_string(),
                file_ids,
                schema_json: String::new(),
            }))
            .await
            .map_err(status_error)?;
        r.into_inner()
            .dataset
            .context("the gateway answered without the dataset")
    }

    pub async fn delete(&self, dataset_id: &str) -> Result<()> {
        let r = self
            .datasets()
            .delete_dataset(self.request(DeleteDatasetRequest {
                dataset_id: dataset_id.to_string(),
            }))
            .await
            .map_err(status_error)?
            .into_inner();
        if !r.success {
            bail!("the gateway did not delete the dataset: {}", r.error);
        }
        Ok(())
    }

    /// A scoped access token for a dataset (what a training node streams with).
    pub async fn token(&self, dataset_id: &str, ttl_seconds: i64) -> Result<(String, i64)> {
        let r = self
            .datasets()
            .create_access_token(self.request(CreateAccessTokenRequest {
                dataset_id: dataset_id.to_string(),
                node_id: String::new(),
                scopes: vec!["read".into(), "stream".into()],
                ttl_seconds,
            }))
            .await
            .map_err(status_error)?
            .into_inner();
        Ok((r.token, r.expires_at))
    }

    /// Stream one file of a dataset into `out`, checking the gateway's SHA-256
    /// trailer and, with `key`, decrypting it (every part authenticated); the
    /// file is written next to `out` first and only renamed into place once it
    /// verifies. Returns the bytes received.
    pub async fn download(
        &self,
        file_id: &str,
        access_token: &str,
        key: Option<&EncryptionKey>,
        out: &Path,
        mut progress: impl FnMut(u64),
    ) -> Result<u64> {
        let mut client =
            DataServiceClient::new(self.channel.clone()).max_decoding_message_size(MAX_MESSAGE);
        let mut stream = client
            .stream_data(StreamDataRequest {
                dataset_id: file_id.to_string(),
                batch_size: 1024,
                shuffle: false,
                prefetch: 4,
                start_epoch: 0,
                access_token: access_token.to_string(),
            })
            .await
            .map_err(status_error)?
            .into_inner();
        let partial = partial_path(out);
        let mut file = tokio::fs::File::create(&partial)
            .await
            .with_context(|| format!("cannot write {}", partial.display()))?;
        let mut hasher = Sha256::new();
        let mut total: u64 = 0;
        let mut trailer: Option<(String, u64)> = None;
        let mut body = DownloadBody::new(key);
        let result: Result<()> = async {
            use tokio::io::AsyncWriteExt;
            while let Some(chunk) = stream.message().await.map_err(status_error)? {
                file.write_all(&body.push(&chunk.data)?).await?;
                hasher.update(&chunk.data);
                total += chunk.data.len() as u64;
                progress(total);
                if chunk.is_last {
                    trailer = Some((chunk.stream_sha256, chunk.total_bytes));
                }
            }
            // The last part is checked here; a file cut short fails.
            file.write_all(&body.finish()?).await?;
            file.flush().await?;
            Ok(())
        }
        .await;
        drop(file);
        if let Err(e) = result {
            let _ = std::fs::remove_file(&partial);
            return Err(e);
        }
        let digest = hex::encode(hasher.finalize());
        match trailer {
            Some((sha, bytes)) if sha.eq_ignore_ascii_case(&digest) && bytes == total => {}
            Some((sha, bytes)) => {
                let _ = std::fs::remove_file(&partial);
                bail!(
                    "the download does not match what the gateway sent ({} bytes, sha256 {}; expected {} bytes, sha256 {}); nothing was written",
                    total, digest, bytes, sha
                );
            }
            None => {
                let _ = std::fs::remove_file(&partial);
                bail!("the stream ended before its last piece; nothing was written");
            }
        }
        std::fs::rename(&partial, out)
            .with_context(|| format!("cannot move the download to {}", out.display()))?;
        Ok(total)
    }
}

/// What an encrypted upload tells the gateway its type is (the real type
/// stays with the owner, like the content).
pub const SEALED_CONTENT_TYPE: &str = "application/vnd.cyxcloud.sealed";

/// `data` sealed with `key` (sealed_file): what the gateway and the storage
/// nodes receive instead of the file.
pub fn seal(data: &[u8], key: &EncryptionKey) -> Result<Vec<u8>> {
    let mut sealer = Sealer::new(key);
    let mut out = Vec::with_capacity(sealed_file::sealed_len(data.len() as u64) as usize);
    out.extend(sealer.push(data).map_err(anyhow::Error::new)?);
    out.extend(sealer.finish().map_err(anyhow::Error::new)?);
    Ok(out)
}

/// The bytes a download writes, from the bytes the gateway streams: as stored
/// when no key is given, else decrypted. A file stored encrypted is never
/// written as ciphertext without a word, and with a key a file stored plain is
/// refused (it may have been put in place of the encrypted one).
pub struct DownloadBody {
    key: Option<EncryptionKey>,
    head: Vec<u8>,
    opener: Option<Opener>,
    decided: bool,
}

impl DownloadBody {
    pub fn new(key: Option<&EncryptionKey>) -> Self {
        Self {
            key: key.cloned(),
            head: Vec::new(),
            opener: None,
            decided: false,
        }
    }

    fn decide(&mut self) -> Result<()> {
        let sealed = sealed_file::is_sealed(&self.head);
        match (&self.key, sealed) {
            (None, true) => bail!(
                "this file is stored encrypted: give the key it was uploaded with (--key-file)"
            ),
            (Some(_), false) => bail!(
                "this file is stored unencrypted, but a key was given; refused, because a file \
                 stored plain in place of an encrypted one is what a substitution looks like \
                 (download it without --key-file if it was uploaded unencrypted)"
            ),
            (Some(key), true) => self.opener = Some(Opener::new(key)),
            (None, false) => {}
        }
        self.decided = true;
        Ok(())
    }

    /// The bytes to write for `data`, the next bytes of the stream.
    pub fn push(&mut self, data: &[u8]) -> Result<Vec<u8>> {
        let data = if self.decided {
            data.to_vec()
        } else {
            self.head.extend_from_slice(data);
            if self.head.len() < sealed_file::MAGIC.len() {
                return Ok(Vec::new());
            }
            self.decide()?;
            std::mem::take(&mut self.head)
        };
        match &mut self.opener {
            Some(opener) => opener.push(&data).map_err(anyhow::Error::new),
            None => Ok(data),
        }
    }

    /// The last bytes to write, once the stream has ended.
    pub fn finish(mut self) -> Result<Vec<u8>> {
        if !self.decided {
            self.decide()?;
            return match self.opener.take() {
                Some(mut opener) => {
                    let mut out = opener.push(&self.head).map_err(anyhow::Error::new)?;
                    out.extend(opener.finish().map_err(anyhow::Error::new)?);
                    Ok(out)
                }
                None => Ok(std::mem::take(&mut self.head)),
            };
        }
        match self.opener.take() {
            Some(opener) => opener.finish().map_err(anyhow::Error::new),
            None => Ok(Vec::new()),
        }
    }
}

/// Words for a gRPC failure.
pub fn status_error(status: tonic::Status) -> anyhow::Error {
    use tonic::Code;
    let hint = match status.code() {
        Code::Unauthenticated => " (sign in again: cyxcloud login)",
        Code::PermissionDenied => " (this account may not do that)",
        Code::NotFound => "",
        Code::Unavailable => " (the gateway is not reachable: cyxcloud doctor)",
        _ => "",
    };
    crate::exit::coded(
        crate::exit::grpc_kind(status.code()),
        format!("{}{}", status.message(), hint),
    )
}

/// `name` as a file name in `dir`: the last path part only, so a name the
/// server sends ("../../.bashrc", "C:\\x") cannot write outside `dir`.
pub fn safe_file_name(dir: &Path, name: &str) -> Option<PathBuf> {
    let last = name.rsplit(['/', '\\']).next()?.trim();
    if last.is_empty() || last == "." || last == ".." || last.contains(':') {
        return None;
    }
    Some(dir.join(last))
}

fn partial_path(out: &Path) -> PathBuf {
    let mut name = out
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".partial");
    out.with_file_name(name)
}

/// The MIME type the gateway records for a file.
pub fn content_type_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("parquet") => "application/vnd.apache.parquet",
        Some("arrow") | Some("feather") | Some("ipc") => "application/vnd.apache.arrow.file",
        Some("csv") => "text/csv",
        Some("json") => "application/json",
        Some("jsonl") => "application/jsonl",
        Some("txt") => "text/plain",
        _ => "application/octet-stream",
    }
}

/// A dataset id, or the id of the one dataset with this name.
pub fn resolve_dataset<'a>(
    datasets: &'a [DatasetInfo],
    name_or_id: &str,
) -> Result<&'a DatasetInfo> {
    if let Some(d) = datasets.iter().find(|d| d.id == name_or_id) {
        return Ok(d);
    }
    let by_prefix: Vec<&DatasetInfo> = if name_or_id.len() >= 8 {
        datasets
            .iter()
            .filter(|d| d.id.starts_with(name_or_id))
            .collect()
    } else {
        Vec::new()
    };
    let by_name: Vec<&DatasetInfo> = datasets.iter().filter(|d| d.name == name_or_id).collect();
    match (by_name.as_slice(), by_prefix.as_slice()) {
        ([one], _) => Ok(one),
        ([], [one]) => Ok(one),
        ([], []) => bail!(
            "no dataset named or with id '{}' (cyxcloud dataset ls)",
            name_or_id
        ),
        (many, _) if many.len() > 1 => bail!(
            "{} datasets are named '{}'; use the id: {}",
            many.len(),
            name_or_id,
            many.iter()
                .map(|d| short_id(&d.id))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        (_, many) => bail!(
            "'{}' matches {} dataset ids; give more of it",
            name_or_id,
            many.len()
        ),
    }
}

pub fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ds(id: &str, name: &str) -> DatasetInfo {
        DatasetInfo {
            id: id.into(),
            name: name.into(),
            ..Default::default()
        }
    }

    #[test]
    fn datasets_are_found_by_name_id_or_id_prefix() {
        let all = vec![
            ds("f8ccb4ed-dda2-4b37-a693-61657fd6a257", "tiny_causal_lm"),
            ds("968cedb3-2fb4-49b6-b2c6-12ca29e2666d", "twonode_blob"),
        ];
        assert_eq!(
            resolve_dataset(&all, "tiny_causal_lm").unwrap().name,
            "tiny_causal_lm"
        );
        assert_eq!(
            resolve_dataset(&all, "968cedb3").unwrap().name,
            "twonode_blob"
        );
        assert_eq!(
            resolve_dataset(&all, "f8ccb4ed-dda2-4b37-a693-61657fd6a257")
                .unwrap()
                .name,
            "tiny_causal_lm"
        );
        assert!(resolve_dataset(&all, "nope")
            .unwrap_err()
            .to_string()
            .contains("dataset ls"));
        assert!(
            resolve_dataset(&all, "968").is_err(),
            "short prefixes are not ids"
        );
    }

    #[test]
    fn two_datasets_with_one_name_need_the_id() {
        let all = vec![ds("aaaaaaaa-1", "x"), ds("bbbbbbbb-2", "x")];
        let err = resolve_dataset(&all, "x").unwrap_err().to_string();
        assert!(
            err.contains("aaaaaaaa") && err.contains("bbbbbbbb"),
            "{err}"
        );
    }

    #[test]
    fn server_file_names_cannot_leave_the_folder() {
        let dir = Path::new("/tmp/out");
        assert_eq!(
            safe_file_name(dir, "tokens.parquet"),
            Some(dir.join("tokens.parquet"))
        );
        assert_eq!(
            safe_file_name(dir, "u-a78/tokens.parquet"),
            Some(dir.join("tokens.parquet"))
        );
        assert_eq!(
            safe_file_name(dir, "../../.bashrc"),
            Some(dir.join(".bashrc"))
        );
        assert_eq!(
            safe_file_name(dir, r"..\..\evil.exe"),
            Some(dir.join("evil.exe"))
        );
        assert_eq!(safe_file_name(dir, ".."), None);
        assert_eq!(safe_file_name(dir, "a/"), None);
        assert_eq!(safe_file_name(dir, "C:evil"), None);
    }

    #[test]
    fn content_types_follow_the_extension() {
        assert_eq!(
            content_type_for(Path::new("a.parquet")),
            "application/vnd.apache.parquet"
        );
        assert_eq!(
            content_type_for(Path::new("a.ARROW")),
            "application/vnd.apache.arrow.file"
        );
        assert_eq!(
            content_type_for(Path::new("a.bin")),
            "application/octet-stream"
        );
    }

    #[test]
    fn partial_downloads_sit_next_to_the_target() {
        assert_eq!(
            partial_path(Path::new("/d/tokens.parquet")),
            PathBuf::from("/d/tokens.parquet.partial")
        );
    }

    /// A gateway that keeps what it is sent, as the storage nodes would hold
    /// it, and streams it back: the CLI's real upload and download paths
    /// against it.
    mod fake_gateway {
        use super::super::*;
        use cyxcloud_protocol::data::data_service_server::{DataService, DataServiceServer};
        use cyxcloud_protocol::data::{
            DataChunk, DatasetInfo as DataInfo, GetDatasetRequest, PrefetchRequest,
            PrefetchResponse,
        };
        use cyxcloud_protocol::datastream::data_stream_service_server::{
            DataStreamService, DataStreamServiceServer,
        };
        use cyxcloud_protocol::datastream::*;
        use std::pin::Pin;
        use std::sync::{Arc, Mutex};
        use tokio_stream::Stream;
        use tonic::{Request, Response, Status, Streaming};

        /// The bytes and the content type the gateway was given.
        type Stored = Arc<Mutex<Option<(Vec<u8>, String)>>>;

        #[derive(Clone, Default)]
        struct Fake {
            stored: Stored,
        }

        fn no<T>() -> Result<Response<T>, Status> {
            Err(Status::unimplemented("not in the fake"))
        }

        #[tonic::async_trait]
        impl DataStreamService for Fake {
            type StreamBatchesStream =
                Pin<Box<dyn Stream<Item = Result<BatchResponse, Status>> + Send + 'static>>;
            async fn stream_batches(
                &self,
                _: Request<StreamBatchesRequest>,
            ) -> Result<Response<Self::StreamBatchesStream>, Status> {
                no()
            }
            async fn get_dataset_info(
                &self,
                _: Request<GetDatasetInfoRequest>,
            ) -> Result<Response<DatasetInfoResponse>, Status> {
                no()
            }
            async fn list_datasets(
                &self,
                _: Request<ListDatasetsRequest>,
            ) -> Result<Response<ListDatasetsResponse>, Status> {
                no()
            }
            async fn create_dataset(
                &self,
                _: Request<CreateDatasetRequest>,
            ) -> Result<Response<CreateDatasetResponse>, Status> {
                no()
            }
            async fn create_access_token(
                &self,
                _: Request<CreateAccessTokenRequest>,
            ) -> Result<Response<AccessTokenResponse>, Status> {
                no()
            }
            async fn revoke_access_token(
                &self,
                _: Request<RevokeAccessTokenRequest>,
            ) -> Result<Response<RevokeAccessTokenResponse>, Status> {
                no()
            }
            async fn verify_dataset(
                &self,
                _: Request<VerifyDatasetRequest>,
            ) -> Result<Response<VerificationResult>, Status> {
                no()
            }
            async fn share_dataset(
                &self,
                _: Request<ShareDatasetRequest>,
            ) -> Result<Response<ShareDatasetResponse>, Status> {
                no()
            }
            async fn list_public_datasets(
                &self,
                _: Request<ListPublicDatasetsRequest>,
            ) -> Result<Response<ListPublicDatasetsResponse>, Status> {
                no()
            }
            async fn upload_file(
                &self,
                request: Request<Streaming<UploadFileRequest>>,
            ) -> Result<Response<UploadFileResponse>, Status> {
                let mut stream = request.into_inner();
                let mut meta = None;
                let mut data = Vec::new();
                while let Some(m) = stream.message().await? {
                    match m.request {
                        Some(upload_file_request::Request::Metadata(x)) => meta = Some(x),
                        Some(upload_file_request::Request::Chunk(c)) => data.extend(c),
                        None => {}
                    }
                }
                let meta = meta.ok_or_else(|| Status::invalid_argument("no metadata"))?;
                // What the real gateway checks before it stores anything.
                assert_eq!(meta.size_bytes as usize, data.len());
                assert_eq!(
                    meta.content_hash,
                    cyxcloud_core::ContentHash::compute(&data)
                        .as_bytes()
                        .to_vec()
                );
                *self.stored.lock().unwrap() = Some((data, meta.content_type));
                Ok(Response::new(UploadFileResponse {
                    file_id: "file-1".into(),
                    success: true,
                    error: String::new(),
                }))
            }
            async fn delete_dataset(
                &self,
                _: Request<DeleteDatasetRequest>,
            ) -> Result<Response<DeleteDatasetResponse>, Status> {
                no()
            }
        }

        #[tonic::async_trait]
        impl DataService for Fake {
            type StreamDataStream =
                Pin<Box<dyn Stream<Item = Result<DataChunk, Status>> + Send + 'static>>;
            async fn stream_data(
                &self,
                _: Request<cyxcloud_protocol::data::StreamDataRequest>,
            ) -> Result<Response<Self::StreamDataStream>, Status> {
                let data = self.stored.lock().unwrap().clone().unwrap_or_default().0;
                let sha = hex::encode(Sha256::digest(&data));
                let total = data.len() as u64;
                let pieces: Vec<Vec<u8>> = data.chunks(100_000).map(|c| c.to_vec()).collect();
                let n = pieces.len();
                let messages: Vec<Result<DataChunk, Status>> = pieces
                    .into_iter()
                    .enumerate()
                    .map(|(i, data)| {
                        let last = i + 1 == n;
                        Ok(DataChunk {
                            batch_index: i as u64,
                            data,
                            is_last: last,
                            stream_sha256: if last { sha.clone() } else { String::new() },
                            total_bytes: if last { total } else { 0 },
                        })
                    })
                    .collect();
                Ok(Response::new(Box::pin(tokio_stream::iter(messages))))
            }
            async fn get_dataset(
                &self,
                _: Request<GetDatasetRequest>,
            ) -> Result<Response<DataInfo>, Status> {
                no()
            }
            async fn prefetch(
                &self,
                _: Request<PrefetchRequest>,
            ) -> Result<Response<PrefetchResponse>, Status> {
                no()
            }
        }

        async fn serve(fake: Fake) -> String {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let incoming = tonic::transport::server::TcpIncoming::from(listener);
            tokio::spawn(async move {
                tonic::transport::Server::builder()
                    .add_service(DataStreamServiceServer::new(fake.clone()))
                    .add_service(DataServiceServer::new(fake))
                    .serve_with_incoming(incoming)
                    .await
                    .unwrap();
            });
            format!("http://{}", addr)
        }

        fn rows(len: usize) -> Vec<u8> {
            let mut out = Vec::new();
            let mut i = 0;
            while out.len() < len {
                out.extend_from_slice(format!("PRIVATE-ROW {:07},label=cat\n", i).as_bytes());
                i += 1;
            }
            out.truncate(len);
            out
        }

        fn has(haystack: &[u8], needle: &[u8]) -> bool {
            haystack.windows(needle.len()).any(|w| w == needle)
        }

        #[tokio::test]
        async fn an_encrypted_upload_sends_no_plain_bytes_and_downloads_back() {
            let fake = Fake::default();
            let url = serve(fake.clone()).await;
            let cloud = Cloud::connect(&url, "test-token", None).await.unwrap();
            let dir = tempfile::tempdir().unwrap();
            let key = EncryptionKey::generate();

            for len in [0usize, 1, 65_536, 2_500_000] {
                let src = dir.path().join("rows.csv");
                let plain = rows(len);
                std::fs::write(&src, &plain).unwrap();
                cloud.upload(&src, Some(&key), |_| {}).await.unwrap();

                let (stored, content_type) = fake.stored.lock().unwrap().clone().unwrap();
                assert_eq!(content_type, SEALED_CONTENT_TYPE);
                assert!(sealed_file::is_sealed(&stored), "len {len}");
                assert_eq!(stored.len() as u64, sealed_file::sealed_len(len as u64));
                assert!(!has(&stored, b"PRIVATE-ROW"), "the gateway saw plain text");

                let out = dir.path().join("back.csv");
                cloud
                    .download("file-1", "token", Some(&key), &out, |_| {})
                    .await
                    .unwrap();
                assert_eq!(std::fs::read(&out).unwrap(), plain, "len {len}");
            }
        }

        #[tokio::test]
        async fn downloads_refuse_a_wrong_key_a_missing_key_and_a_plain_substitute() {
            let fake = Fake::default();
            let url = serve(fake.clone()).await;
            let cloud = Cloud::connect(&url, "test-token", None).await.unwrap();
            let dir = tempfile::tempdir().unwrap();
            let src = dir.path().join("rows.csv");
            std::fs::write(&src, rows(300_000)).unwrap();
            let key = EncryptionKey::generate();
            cloud.upload(&src, Some(&key), |_| {}).await.unwrap();
            let out = dir.path().join("back.csv");

            let wrong = cloud
                .download(
                    "file-1",
                    "t",
                    Some(&EncryptionKey::generate()),
                    &out,
                    |_| {},
                )
                .await
                .unwrap_err();
            assert!(format!("{wrong:#}").contains("not the one"), "{wrong:#}");
            let missing = cloud
                .download("file-1", "t", None, &out, |_| {})
                .await
                .unwrap_err();
            assert!(format!("{missing:#}").contains("--key-file"), "{missing:#}");

            // A changed byte in the middle: refused, and nothing is left behind.
            {
                let mut stored = fake.stored.lock().unwrap();
                let bytes = &mut stored.as_mut().unwrap().0;
                let mid = bytes.len() / 2;
                bytes[mid] ^= 1;
            }
            // (the fake's SHA-256 trailer is of the changed bytes: only the
            // encryption can notice)
            assert!(cloud
                .download("file-1", "t", Some(&key), &out, |_| {})
                .await
                .is_err());

            // The file replaced by a plain one.
            cloud.upload(&src, None, |_| {}).await.unwrap();
            let plain = cloud
                .download("file-1", "t", Some(&key), &out, |_| {})
                .await
                .unwrap_err();
            assert!(format!("{plain:#}").contains("unencrypted"), "{plain:#}");
            assert!(!out.exists() && !partial_path(&out).exists());

            // Without a key, a plain file downloads as before.
            cloud
                .download("file-1", "t", None, &out, |_| {})
                .await
                .unwrap();
            assert_eq!(std::fs::read(&out).unwrap(), rows(300_000));
        }

        #[test]
        fn short_streams_are_decided_at_the_end() {
            let key = EncryptionKey::generate();
            // A 3-byte plain file, without a key: written as is.
            let mut body = DownloadBody::new(None);
            assert!(body.push(b"abc").unwrap().is_empty());
            assert_eq!(body.finish().unwrap(), b"abc");
            // With a key it is refused.
            let mut body = DownloadBody::new(Some(&key));
            body.push(b"abc").unwrap();
            assert!(body.finish().is_err());
            // A sealed file fed one byte at a time.
            let sealed = seal(b"hello", &key).unwrap();
            let mut body = DownloadBody::new(Some(&key));
            let mut out = Vec::new();
            for b in &sealed {
                out.extend(body.push(std::slice::from_ref(b)).unwrap());
            }
            out.extend(body.finish().unwrap());
            assert_eq!(out, b"hello");
        }
    }
}

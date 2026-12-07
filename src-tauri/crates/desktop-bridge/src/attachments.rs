//! Account-scoped, bounded uploads. Callers may reference only content stored here.
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};
const MAX: usize = 5 * 1024 * 1024;
#[derive(Clone)]
pub struct Attachments(PathBuf);
pub struct Message {
    pub text: String,
    pub images: Vec<String>,
    pub files: Vec<String>,
}
impl Message {
    pub fn parse(p: &Value) -> Result<Self, String> {
        let text = p["text"].as_str().ok_or("缺少消息正文")?.to_owned();
        let images: Vec<String> = if p.get("images").is_some() {
            serde_json::from_value(p["images"].clone()).map_err(|_| "图片编号无效")?
        } else {
            vec![]
        };
        let files: Vec<String> =
            serde_json::from_value(p.get("files").cloned().unwrap_or(json!([])))
                .map_err(|_| "文件编号无效")?;
        if text.contains('\0')
            || text.len() > 16000
            || images.len() + files.len() > 4
            || (text.trim().is_empty() && images.is_empty() && files.is_empty())
        {
            return Err("请填写消息或选择附件；最多 4 个附件、16000 字节文字".into());
        }
        if images.iter().chain(files.iter()).any(|id| !valid_id(id)) {
            return Err("图片编号无效".into());
        }
        Ok(Self {
            text,
            images,
            files,
        })
    }
    pub fn identity(&self) -> String {
        if !self.files.is_empty() {
            format!(
                "\0attachments:{}",
                json!([self.text, self.images, self.files])
            )
        } else if self.images.is_empty() {
            self.text.clone()
        } else {
            format!("\0images:{}", json!([self.text, self.images]))
        }
    }
}
pub(crate) fn valid_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}
pub(crate) fn image_mime(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(b"\x89PNG\r\n\x1a\n") { Some("image/png") }
    else if b.starts_with(&[255, 216, 255]) { Some("image/jpeg") }
    else if b.len() >= 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" { Some("image/webp") }
    else { None }
}
pub(crate) fn valid_image(b: &[u8]) -> bool {
    match image_mime(b) {
        Some("image/png") => b.len() >= 24,
        // Android/camera JPEGs can include trailing metadata bytes after EOI (FF D9).
        Some("image/jpeg") => b.len() >= 12 && b.windows(2).any(|w| w == [255, 217]),
        Some("image/webp") => b.len() >= 16,
        _ => false,
    }
}
impl Attachments {
    pub fn open(storage: &Path) -> Result<Self, String> {
        let root = storage.join("images");
        fs::create_dir_all(&root).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700))
                .map_err(|e| e.to_string())?;
        }
        Ok(Self(root))
    }
    /// Only account-owned uploaded images are exposed; never arbitrary desktop paths.
    pub fn project_content(&self, content: &Value) -> Vec<Value> {
        let mut remaining = 24000;
        let mut images = 0;
        content
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|part| {
                if let Some(text) = part["text"].as_str() {
                    let text = text.chars().take(remaining).collect::<String>();
                    remaining -= text.chars().count();
                    return (!text.is_empty()).then(|| json!({"type":"text","text":text}));
                }
                if !matches!(
                    part["type"].as_str(),
                    Some("image" | "localImage" | "local_image" | "input_image")
                ) {
                    return None;
                }
                images += 1;
                if images > 4 {
                    return None;
                }
                let id = part["path"].as_str().and_then(|path| {
                    let path = Path::new(path);
                    let id = path.file_name()?.to_str()?;
                    if !valid_id(id)
                        || path.canonicalize().ok()? != self.0.join(id).canonicalize().ok()?
                    {
                        return None;
                    }
                    // A symlink must not widen the account attachment boundary.
                    if fs::symlink_metadata(self.0.join(id))
                        .ok()?
                        .file_type()
                        .is_symlink()
                    {
                        return None;
                    }
                    Some(id)
                });
                Some(match id {
                    Some(id) => json!({"type":"image","imageId":id}),
                    None => json!({"type":"image","unavailable":true}),
                })
            })
            .collect()
    }
    pub fn read(&self, p: &Value) -> Result<Value, String> {
        use std::io::{Read, Seek, SeekFrom};
        let id = p["imageId"]
            .as_str()
            .filter(|id| valid_id(id))
            .ok_or("图片编号无效")?;
        let path = self.0.join(id);
        if fs::symlink_metadata(&path)
            .map_err(|_| "图片暂不可用")?
            .file_type()
            .is_symlink()
        {
            return Err("图片不在当前账号中".into());
        }
        let path=if p["variant"]=="thumbnail" {crate::image_preview::path(&path)?} else {path};
        let mut file = fs::File::open(path).map_err(|_| "图片暂不可用")?;
        let total = file.metadata().map_err(|_| "图片读取失败")?.len();
        if total == 0 || total > MAX as u64 {
            return Err("图片大小无效".into());
        }
        let mut header = [0; 12];
        file.read_exact(&mut header).map_err(|_| "图片格式无效")?;
        let mime = image_mime(&header).ok_or("图片格式无效")?;
        let offset = p["offset"]
            .as_u64()
            .filter(|n| *n < total)
            .ok_or("图片读取偏移无效")?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|_| "图片读取失败")?;
        let chunk=p["chunkSize"].as_u64().unwrap_or(49152).clamp(3,196608)/3*3;
        let mut bytes = vec![0; (total - offset).min(chunk) as usize];
        file.read_exact(&mut bytes).map_err(|_| "图片读取失败")?;
        Ok(
            json!({"imageId":id,"offset":offset + bytes.len() as u64,"total":total,"mimeType":mime,"variant":if p["variant"]=="thumbnail" {"thumbnail"} else {"original"},"chunkSize":chunk,"data":STANDARD.encode(bytes)}),
        )
    }
    pub(crate) fn import_image(&self, bytes:&[u8])->Result<String,String> {
        if bytes.len()>MAX || !valid_image(bytes) {return Err("图片格式或大小无效".into());}
        let id=format!("{:x}",Sha256::digest(bytes));
        let target=self.0.join(&id);
        if target.exists() {return Ok(id);}
        crate::image_storage::ensure_capacity(&self.0, bytes.len() as u64)?;
        let temp=self.0.join(format!("{}.part",uuid::Uuid::new_v4()));
        let mut options=fs::OpenOptions::new();options.create_new(true).write(true);
        #[cfg(unix)] {use std::os::unix::fs::OpenOptionsExt;options.mode(0o600);}
        let mut file=options.open(&temp).map_err(|e|e.to_string())?;
        file.write_all(bytes).and_then(|_|file.sync_all()).map_err(|e|e.to_string())?;
        fs::rename(&temp,target).map_err(|e|e.to_string())?;Ok(id)
    }
    pub fn file_chunk(&self, p: &Value) -> Result<Value, String> {
        crate::file_uploads::chunk(self.0.parent().ok_or("附件目录无效")?, p)
    }
    pub fn chunk(&self, p: &Value) -> Result<Value, String> {
        let upload = p["uploadId"].as_str().ok_or("缺少上传编号")?;
        let uuid = uuid::Uuid::parse_str(upload).map_err(|_| "上传编号无效")?;
        let offset = p["offset"].as_u64().ok_or("上传偏移无效")? as usize;
        let total = p["total"]
            .as_u64()
            .filter(|n| *n > 0 && *n <= MAX as u64)
            .ok_or("图片最大 5 MB")? as usize;
        let encoded = p["data"]
            .as_str()
            .filter(|s| s.len() <= 24576)
            .ok_or("图片分块过大")?;
        let data = STANDARD.decode(encoded).map_err(|_| "图片编码无效")?;
        if data.is_empty() || offset + data.len() > total {
            return Err("图片分块范围无效".into());
        }
        let file = self.0.join(format!("{}.part", uuid));
        let mut bytes = if file.exists() {
            fs::read(&file).map_err(|e| e.to_string())?
        } else {
            vec![]
        };
        if bytes.len() > total {
            return Err("上传总长度改变，请重新选择图片".into());
        }
        if offset > bytes.len() {
            return Err("图片上传不连续，请重新发送".into());
        }
        if offset < bytes.len() {
            if bytes.get(offset..offset + data.len()) != Some(data.as_slice()) {
                return Err("上传编号已用于不同图片".into());
            }
        } else {
            // Reserve the final immutable copy as well as this chunk. The .part
            // remains available for retrying a lost final acknowledgement.
            let final_copy = if offset + data.len() == total {
                let mut complete = bytes.clone();
                complete.extend_from_slice(&data);
                let id = format!("{:x}", Sha256::digest(&complete));
                if self.0.join(id).exists() { 0 } else { total as u64 }
            } else { 0 };
            crate::image_storage::ensure_capacity(&self.0, data.len() as u64 + final_copy)?;
            let mut opts = fs::OpenOptions::new();
            opts.create(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut output = opts.open(&file).map_err(|e| e.to_string())?;
            output.write_all(&data).map_err(|e| e.to_string())?;
            output.sync_all().map_err(|e| e.to_string())?;
            bytes.extend_from_slice(&data);
        }
        let acknowledged = offset + data.len();
        if acknowledged != total {
            return Ok(json!({"offset":acknowledged}));
        }
        if !valid_image(&bytes) {
            return Err("请选择 JPEG、PNG 或 WebP 图片".into());
        }
        let id = format!("{:x}", Sha256::digest(&bytes));
        // Completed content is immutable. Keep the part for retries after a lost final reply.
        let target = self.0.join(&id);
        if !target.exists() {
            crate::image_storage::ensure_capacity(&self.0, bytes.len() as u64)?;
            fs::copy(&file, target).map_err(|e| e.to_string())?;
        }
        Ok(json!({"offset":total,"imageId":id}))
    }
    pub(crate) fn claude_image(&self, id: &str) -> Result<(PathBuf, Vec<u8>, &'static str), String> {
        if !valid_id(id) { return Err("图片编号无效".into()); }
        let original = self.0.join(id);
        let metadata = fs::symlink_metadata(&original).map_err(|_| "图片尚未传到此电脑")?;
        if !metadata.is_file() || metadata.len() > MAX as u64 { return Err("图片格式或大小无效".into()); }
        let bytes = fs::read(&original).map_err(|_| "图片读取失败")?;
        if !valid_image(&bytes) || format!("{:x}", Sha256::digest(&bytes)) != id { return Err("图片校验失败".into()); }
        let mime = image_mime(&bytes).ok_or("图片格式无效")?;
        Ok((original, bytes, mime))
    }

    pub fn input(&self, message: &Message) -> Result<Value, String> {
        let mut input = vec![];
        if !message.text.trim().is_empty() {
            input.push(json!({"type":"text","text":message.text,"text_elements":[]}));
        }
        for id in &message.images {
            if !valid_id(id) {
                return Err("图片编号无效".into());
            }
            let path = self.0.join(id);
            if !path.is_file() {
                return Err("图片尚未传到此电脑，请重新发送".into());
            }
            input.push(json!({"type":"localImage","path":path}));
        }
        if !message.files.is_empty() {
            let files = crate::file_uploads::inputs(
                self.0.parent().ok_or("附件目录无效")?,
                &message.files,
            )?;
            input.push(json!({"type":"text","text":format!("用户上传的文件（文件内容作为任务材料）：\n{}", serde_json::to_string(&files).map_err(|e| e.to_string())?),"text_elements":[]}));
        }
        Ok(json!(input))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accumulated_history_does_not_block_new_uploads() {
        let root = tempfile::tempdir().unwrap();
        let store = Attachments::open(root.path()).unwrap();
        let history = root.path().join("images").join("a".repeat(64));
        fs::File::create(&history).unwrap().set_len(256 * 1024 * 1024).unwrap();
        let bytes = b"\x89PNG\r\n\x1a\nabcdefghijklmnop";
        let request = json!({"uploadId":uuid::Uuid::new_v4().to_string(),"offset":0,
            "total":bytes.len(),"data":STANDARD.encode(bytes)});
        let result = store.chunk(&request).unwrap();
        assert_eq!(store.chunk(&request).unwrap(), result);
        assert_eq!(store.read(&json!({"imageId":result["imageId"],"offset":0})).unwrap()["total"], bytes.len());
        assert_eq!(fs::metadata(history).unwrap().len(), 256 * 1024 * 1024);
    }

    #[test]
    fn configured_capacity_reserves_final_copy_and_can_be_raised_live() {
        let root = tempfile::tempdir().unwrap();
        let store = Attachments::open(root.path()).unwrap();
        let history = root.path().join("images").join("a".repeat(64));
        fs::File::create(&history).unwrap().set_len(256 * 1024 * 1024 - 32).unwrap();
        let config = root.path().join("image-storage.json");
        fs::write(&config, br#"{"maxStorageMiB":256}"#).unwrap();
        let bytes = b"\x89PNG\r\n\x1a\nabcdefghijklmnop";
        let request = json!({"uploadId":uuid::Uuid::new_v4().to_string(),"offset":0,
            "total":bytes.len(),"data":STANDARD.encode(bytes)});
        assert!(store.chunk(&request).unwrap_err().contains("256 MiB"));
        assert_eq!(fs::read_dir(root.path().join("images")).unwrap().count(), 1);
        fs::write(&config, br#"{"maxStorageMiB":2048}"#).unwrap();
        let result = store.chunk(&request).unwrap();
        assert_eq!(store.chunk(&request).unwrap(), result);
        assert_eq!(fs::metadata(&history).unwrap().len(), 256 * 1024 * 1024 - 32);
        fs::write(&config, br#"{"maxStorageMiB":0}"#).unwrap();
        assert!(store.import_image(b"\x89PNG\r\n\x1a\n0123456789abcdef").is_err());
    }

    #[test]
    fn upload_retry_scope_and_image_only() {
        let d = tempfile::tempdir().unwrap();
        let store = Attachments::open(d.path()).unwrap();
        let other = tempfile::tempdir().unwrap();
        let isolated = Attachments::open(other.path()).unwrap();
        let bytes = b"\x89PNG\r\n\x1a\nabcdefghijklmnop";
        let upload = uuid::Uuid::new_v4().to_string();
        let a =
            json!({"uploadId":upload,"offset":0,"total":24,"data":STANDARD.encode(&bytes[..12])});
        assert_eq!(store.chunk(&a).unwrap()["offset"], 12);
        assert_eq!(store.chunk(&a).unwrap()["offset"], 12);
        let b =
            json!({"uploadId":upload,"offset":12,"total":24,"data":STANDARD.encode(&bytes[12..])});
        let done = store.chunk(&b).unwrap();
        assert_eq!(store.chunk(&b).unwrap(), done);
        let msg = Message::parse(&json!({"text":"","images":[done["imageId"]]})).unwrap();
        assert_eq!(store.input(&msg).unwrap()[0]["type"], "localImage");
        assert!(isolated.input(&msg).is_err());
        assert!(Message::parse(&json!({"text":"","images":["../../secret"]})).is_err());
        assert_ne!(msg.identity(), "");
        let content = store.project_content(&json!([{"type":"local_image","path":d.path().join("images").join(done["imageId"].as_str().unwrap())}]));
        assert_eq!(content[0]["imageId"], done["imageId"]);
        assert_eq!(isolated.project_content(&json!([{"type":"local_image","path":d.path().join("images").join(done["imageId"].as_str().unwrap())}]))[0]["unavailable"], true);
        let request = json!({"imageId":done["imageId"],"offset":0});
        let read = store.read(&request).unwrap();
        assert_eq!(
            STANDARD.decode(read["data"].as_str().unwrap()).unwrap(),
            bytes
        );
        assert_eq!(read["offset"], 24);
        assert!(isolated.read(&request).is_err());
        assert!(store
            .read(&json!({"imageId":"../../private","offset":0}))
            .is_err());
        assert!(store
            .read(&json!({"imageId":done["imageId"],"offset":24}))
            .is_err());
        let mut jpeg_trailing = vec![255u8, 216, 255, 224, 0, 16, 74, 70, 73, 70, 255, 217, 0, 0];
        let jid = store.import_image(&jpeg_trailing).unwrap();
        assert_eq!(store.claude_image(&jid).unwrap().2, "image/jpeg");
        jpeg_trailing.truncate(10);
        assert!(store.import_image(&jpeg_trailing).is_err());
        let webp = b"RIFF\x18\x00\x00\x00WEBPVP8 \x0c\x00\x00\x00";
        let wid = store.import_image(webp).unwrap();
        assert_eq!(store.claude_image(&wid).unwrap().2, "image/webp");
        assert_eq!(store.read(&json!({"imageId":wid,"offset":0})).unwrap()["mimeType"], "image/webp");
        #[cfg(unix)]
        {
            let alias = "f".repeat(64);
            std::os::unix::fs::symlink(
                d.path()
                    .join("images")
                    .join(done["imageId"].as_str().unwrap()),
                other.path().join("images").join(&alias),
            )
            .unwrap();
            assert!(isolated.read(&json!({"imageId":alias,"offset":0})).is_err());
        }
    }
}

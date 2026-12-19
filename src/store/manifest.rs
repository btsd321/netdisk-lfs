//! 分片对象的提交清单（manifest）：版本化 JSON 的序列化与严格校验。
//!
//! 清单是分片对象的唯一提交点：只有它出现在 `manifests/<aa>/<bb>/<oid>`，对象才
//! 算存在。读取方必须把「文件存在但解析/校验失败」当成损坏报错，不能退回直接对象
//! 或伪装成不存在。

use serde::{Deserialize, Serialize};

use crate::store::{Oid, OidError};

/// 当前支持的清单版本。
pub(crate) const MANIFEST_VERSION: u32 = 1;

/// 经过校验的清单。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Manifest {
    /// 逻辑对象 oid；构造时已与请求 oid 核对。
    pub(crate) oid: Oid,
    /// 逻辑对象总大小（字节）。
    pub(crate) size: u64,
    /// 固定分片大小（字节）；最后一片可以更短。
    pub(crate) chunk_size: u64,
    /// 按偏移顺序排列的分片。
    pub(crate) chunks: Vec<ManifestChunk>,
}

/// 清单中的一片。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ManifestChunk {
    /// 分片内容的 sha256，也是分片存储路径名。
    pub(crate) oid: Oid,
    /// 分片字节数。
    pub(crate) size: u64,
}

/// 线上格式：字段名参与持久化，必须与规划 4.2 保持一致。
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestWire {
    version: u32,
    oid: String,
    size: u64,
    chunk_size: u64,
    chunks: Vec<ManifestChunkWire>,
}

/// 线上格式的单片。
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestChunkWire {
    oid: String,
    size: u64,
}

/// 只用于先读出 `version`：这样 v2 清单即使带了新字段，也能报「不支持的版本」
/// 而不是晦涩的 unknown field。
#[derive(Debug, Deserialize)]
struct VersionProbe {
    version: u32,
}

/// 清单解析或校验失败的原因。
///
/// 全部是数据损坏/不兼容信号，调用方必须作为错误上报，不能当成「清单不存在」。
///
/// 原始输入（oid 字符串）只保留截断后的预览，并用 `{:?}` 渲染转义控制字符，避免把
/// 清单里的换行/终端控制序列或超大字符串直接带进日志与 HTTP 错误体（对齐
/// [`OidError`] 的 CWE-117 防护）。
#[derive(Debug, thiserror::Error)]
pub(crate) enum ManifestError {
    /// JSON 语法错误、字段缺失/类型不符或含未知字段（version 1）。
    #[error("清单 JSON 无效：{0}")]
    Json(#[from] serde_json::Error),
    /// 版本号不是当前支持的 1。
    #[error("不支持的清单版本 {0}")]
    UnsupportedVersion(u32),
    /// 清单里的 oid 无法解析。
    #[error("清单中的 {field} 不是合法 oid：{value:?}")]
    InvalidOid {
        /// 出错字段名，便于定位。
        field: &'static str,
        /// 出错原始字符串的截断预览（不含控制字符的原始形态，显示时转义）。
        value: String,
        /// 底层解析错误。
        #[source]
        source: OidError,
    },
    /// oid 不是规范的小写十六进制（大小写混用会让路径歧义）。
    #[error("清单中的 {field} 不是规范的小写 oid：{value:?}")]
    NonCanonicalOid {
        /// 出错字段名。
        field: &'static str,
        /// 出错原始字符串的截断预览（显示时转义）。
        value: String,
    },
    /// 清单声明的 oid 与读取路径对应的 oid 不一致。
    #[error("清单 oid 与请求对象不符：清单 {found}，请求 {expected}")]
    OidMismatch {
        /// 清单内的 oid。
        found: String,
        /// 请求的 oid。
        expected: String,
    },
    /// 清单的 `chunk_size` 为 0，无法定义固定分片规则。
    #[error("清单 chunk_size 必须大于 0")]
    ZeroChunkSize,
    /// 清单描述的是未超过阈值的对象，不应使用分片布局。
    #[error("清单对象大小 {size} 必须大于 chunk_size {chunk_size}")]
    NotChunked {
        /// 清单声明的对象大小。
        size: u64,
        /// 清单声明的分片大小。
        chunk_size: u64,
    },
    /// 分片数量与固定分片规则推导出的数量不一致。
    #[error("清单分片数量不符：按大小应为 {expected}，实际 {actual}")]
    ChunkCountMismatch {
        /// 由 size/chunk_size 推导的数量。
        expected: u64,
        /// 清单实际列出的数量。
        actual: u64,
    },
    /// 某一片的大小不符合固定分片规则。
    #[error("清单第 {index} 个分片大小不符：应为 {expected}，实际 {actual}")]
    ChunkSizeMismatch {
        /// 从 0 开始的分片序号。
        index: usize,
        /// 按规则应为的大小。
        expected: u64,
        /// 清单里写的大小。
        actual: u64,
    },
    /// 各片大小之和与声明的对象大小不符。
    #[error("清单分片大小之和 {sum} 与对象大小 {declared} 不符")]
    SizeSumMismatch {
        /// 清单声明的对象大小。
        declared: u64,
        /// 各片大小之和。
        sum: u64,
    },
    /// 大小计算溢出（畸形清单）。
    #[error("清单大小计算溢出")]
    SizeOverflow,
    /// 分片数量无法用 `u64` 表示（畸形清单）。
    #[error("清单分片数量超出 u64 范围")]
    ChunkCountOverflow,
}

impl Manifest {
    /// 由分片列表构造并校验清单。
    pub(crate) fn new(
        oid: &Oid,
        size: u64,
        chunk_size: u64,
        chunks: Vec<ManifestChunk>,
    ) -> Result<Self, ManifestError> {
        let manifest = Self { oid: oid.clone(), size, chunk_size, chunks };
        manifest.validate()?;
        Ok(manifest)
    }

    /// 解析并校验清单；`expected_oid` 是读取路径对应的逻辑对象 oid。
    pub(crate) fn from_bytes(bytes: &[u8], expected_oid: &Oid) -> Result<Self, ManifestError> {
        let probe: VersionProbe = serde_json::from_slice(bytes)?;
        if probe.version != MANIFEST_VERSION {
            return Err(ManifestError::UnsupportedVersion(probe.version));
        }
        let wire: ManifestWire = serde_json::from_slice(bytes)?;
        let oid = parse_canonical_oid(&wire.oid, "oid")?;
        if &oid != expected_oid {
            return Err(ManifestError::OidMismatch {
                found: oid.to_string(),
                expected: expected_oid.to_string(),
            });
        }
        let mut chunks = Vec::with_capacity(wire.chunks.len());
        for chunk in wire.chunks {
            chunks.push(ManifestChunk {
                oid: parse_canonical_oid(&chunk.oid, "chunks[].oid")?,
                size: chunk.size,
            });
        }
        let manifest = Self { oid, size: wire.size, chunk_size: wire.chunk_size, chunks };
        manifest.validate()?;
        Ok(manifest)
    }

    /// 序列化为紧凑 JSON；序列化前再校验一次，避免把内部不一致的清单写出去。
    pub(crate) fn to_bytes(&self) -> Result<Vec<u8>, ManifestError> {
        self.validate()?;
        let wire = ManifestWire {
            version: MANIFEST_VERSION,
            oid: self.oid.to_string(),
            size: self.size,
            chunk_size: self.chunk_size,
            chunks: self
                .chunks
                .iter()
                .map(|chunk| ManifestChunkWire { oid: chunk.oid.to_string(), size: chunk.size })
                .collect(),
        };
        Ok(serde_json::to_vec(&wire)?)
    }

    /// 固定分片规则校验：总大小、数量、逐片大小与总和。
    fn validate(&self) -> Result<(), ManifestError> {
        if self.chunk_size == 0 {
            return Err(ManifestError::ZeroChunkSize);
        }
        if self.size <= self.chunk_size {
            return Err(ManifestError::NotChunked { size: self.size, chunk_size: self.chunk_size });
        }
        let expected_chunks = self.size.div_ceil(self.chunk_size);
        let actual_chunks =
            u64::try_from(self.chunks.len()).map_err(|_| ManifestError::ChunkCountOverflow)?;
        if actual_chunks != expected_chunks {
            return Err(ManifestError::ChunkCountMismatch {
                expected: expected_chunks,
                actual: actual_chunks,
            });
        }
        let full_chunks = expected_chunks
            .checked_sub(1)
            .and_then(|count| count.checked_mul(self.chunk_size))
            .ok_or(ManifestError::SizeOverflow)?;
        let last_chunk_size =
            self.size.checked_sub(full_chunks).ok_or(ManifestError::SizeOverflow)?;
        let mut sum = 0_u64;
        let last_index = self.chunks.len().saturating_sub(1);
        for (index, chunk) in self.chunks.iter().enumerate() {
            let expected = if index == last_index { last_chunk_size } else { self.chunk_size };
            if chunk.size != expected {
                return Err(ManifestError::ChunkSizeMismatch {
                    index,
                    expected,
                    actual: chunk.size,
                });
            }
            sum = sum.checked_add(chunk.size).ok_or(ManifestError::SizeOverflow)?;
        }
        if sum != self.size {
            return Err(ManifestError::SizeSumMismatch { declared: self.size, sum });
        }
        Ok(())
    }
}

/// 解析并要求规范小写形式；清单是落盘契约，大写 oid 视为损坏而不是自动归一化。
fn parse_canonical_oid(raw: &str, field: &'static str) -> Result<Oid, ManifestError> {
    let value = preview_value(raw);
    let oid = Oid::parse(raw).map_err(|source| ManifestError::InvalidOid {
        field,
        value: value.clone(),
        source,
    })?;
    if oid.as_str() != raw {
        return Err(ManifestError::NonCanonicalOid { field, value });
    }
    Ok(oid)
}

/// 错误消息里保留的原始值最大字符数：oid 正常只有 64 字符，超长输入只留前缀。
const VALUE_PREVIEW_CHARS: usize = 64;

/// 截断清单里的原始字符串，避免超大值撑爆日志与错误响应。
fn preview_value(raw: &str) -> String {
    let mut chars = raw.chars();
    let mut preview: String = chars.by_ref().take(VALUE_PREVIEW_CHARS).collect();
    if chars.next().is_some() {
        preview.push('…');
    }
    preview
}

#[cfg(test)]
mod tests {
    use super::{MANIFEST_VERSION, Manifest, ManifestChunk, ManifestError};
    use crate::store::Oid;

    fn oid(byte: &str) -> Oid {
        Oid::parse(&byte.repeat(64)).expect("合法 oid")
    }

    fn valid_chunks() -> Vec<ManifestChunk> {
        vec![
            ManifestChunk { oid: oid("a"), size: 4 },
            ManifestChunk { oid: oid("b"), size: 4 },
            ManifestChunk { oid: oid("c"), size: 2 },
        ]
    }

    #[test]
    fn given_valid_parts_when_roundtrip_then_json_fields_and_values_preserved() {
        let object = oid("1");
        let manifest = Manifest::new(&object, 10, 4, valid_chunks()).expect("合法清单");

        let bytes = manifest.to_bytes().expect("序列化清单");
        let parsed: serde_json::Value = serde_json::from_slice(&bytes).expect("JSON");

        assert_eq!(parsed["version"], MANIFEST_VERSION);
        assert_eq!(parsed["oid"], object.as_str());
        assert_eq!(parsed["size"], 10);
        assert_eq!(parsed["chunk_size"], 4);
        assert_eq!(parsed["chunks"].as_array().map(Vec::len), Some(3));
        assert_eq!(parsed["chunks"][2]["size"], 2);
        assert_eq!(Manifest::from_bytes(&bytes, &object).expect("解析清单"), manifest);
    }

    #[test]
    fn given_unsupported_version_when_parse_then_rejected_before_unknown_fields() {
        let object = oid("1");
        let bytes = br#"{"version":2,"oid":"1111111111111111111111111111111111111111111111111111111111111111","size":10,"chunk_size":4,"chunks":[],"future":true}"#;

        let err = Manifest::from_bytes(bytes, &object).expect_err("版本 2 应被拒绝");

        assert!(matches!(err, ManifestError::UnsupportedVersion(2)), "实际错误：{err}");
    }

    #[test]
    fn given_version_one_unknown_field_when_parse_then_rejected() {
        let object = oid("1");
        let manifest = Manifest::new(&object, 10, 4, valid_chunks()).expect("合法清单");
        let mut value: serde_json::Value =
            serde_json::from_slice(&manifest.to_bytes().expect("序列化")).expect("JSON");
        value["extra"] = serde_json::Value::Bool(true);
        let bytes = serde_json::to_vec(&value).expect("序列化");

        let err = Manifest::from_bytes(&bytes, &object).expect_err("未知字段应被拒绝");

        assert!(matches!(err, ManifestError::Json(_)), "实际错误：{err}");
    }

    #[test]
    fn given_oid_mismatch_when_parse_then_rejected() {
        let manifest = Manifest::new(&oid("1"), 10, 4, valid_chunks()).expect("合法清单");

        let bytes = manifest.to_bytes().expect("序列化");
        let err = Manifest::from_bytes(&bytes, &oid("2")).expect_err("oid 不符应被拒绝");

        assert!(matches!(err, ManifestError::OidMismatch { .. }), "实际错误：{err}");
    }

    #[test]
    fn given_noncanonical_oid_when_parse_then_rejected() {
        let object = oid("1");
        let manifest = Manifest::new(&object, 10, 4, valid_chunks()).expect("合法清单");
        let mut value: serde_json::Value =
            serde_json::from_slice(&manifest.to_bytes().expect("序列化")).expect("JSON");
        value["chunks"][0]["oid"] = serde_json::Value::String("A".repeat(64));
        let bytes = serde_json::to_vec(&value).expect("序列化");

        let err = Manifest::from_bytes(&bytes, &object).expect_err("大写 oid 应被拒绝");

        assert!(matches!(err, ManifestError::NonCanonicalOid { .. }), "实际错误：{err}");
    }

    #[test]
    fn given_invalid_chunk_oid_when_parse_then_rejected() {
        let object = oid("1");
        let manifest = Manifest::new(&object, 10, 4, valid_chunks()).expect("合法清单");
        let mut value: serde_json::Value =
            serde_json::from_slice(&manifest.to_bytes().expect("序列化")).expect("JSON");
        value["chunks"][0]["oid"] = serde_json::Value::String("not-hex".to_owned());
        let bytes = serde_json::to_vec(&value).expect("序列化");

        let err = Manifest::from_bytes(&bytes, &object).expect_err("非法分片 oid 应被拒绝");

        assert!(matches!(err, ManifestError::InvalidOid { .. }), "实际错误：{err}");
    }

    #[test]
    fn given_control_or_huge_oid_when_parse_then_error_escapes_and_truncates() {
        let object = oid("1");
        let bad_oid = format!("bad\n\u{1b}[31m{}", "a".repeat(200));
        let manifest = serde_json::json!({
            "version": 1,
            "oid": bad_oid,
            "size": 10,
            "chunk_size": 4,
            "chunks": [],
        });
        let bytes = serde_json::to_vec(&manifest).expect("序列化");

        let err = Manifest::from_bytes(&bytes, &object).expect_err("非法 oid 应被拒绝");

        let message = err.to_string();
        assert!(!message.contains('\n'), "错误消息不得包含未转义换行：{message}");
        assert!(!message.contains('\u{1b}'), "错误消息不得包含未转义控制字符：{message}");
        assert!(message.contains("\\n"), "换行应以 Debug 转义形式出现：{message}");
        assert!(message.contains('…'), "超长原始值应截断：{message}");
        assert!(message.len() < 300, "错误消息应只保留截断预览：{message}");
    }

    #[test]
    fn given_bad_geometry_when_validate_then_rejected() {
        let object = oid("1");

        let zero_chunk =
            Manifest::new(&object, 10, 0, valid_chunks()).expect_err("chunk_size=0 应被拒绝");
        assert!(matches!(zero_chunk, ManifestError::ZeroChunkSize));

        let not_chunked =
            Manifest::new(&object, 4, 4, vec![ManifestChunk { oid: oid("a"), size: 4 }])
                .expect_err("size<=chunk_size 应被拒绝");
        assert!(matches!(not_chunked, ManifestError::NotChunked { .. }));

        let wrong_count =
            Manifest::new(&object, 10, 4, vec![ManifestChunk { oid: oid("a"), size: 4 }])
                .expect_err("数量不符应被拒绝");
        assert!(matches!(wrong_count, ManifestError::ChunkCountMismatch { .. }));

        let wrong_size = Manifest::new(
            &object,
            10,
            4,
            vec![
                ManifestChunk { oid: oid("a"), size: 3 },
                ManifestChunk { oid: oid("b"), size: 4 },
                ManifestChunk { oid: oid("c"), size: 3 },
            ],
        )
        .expect_err("分片大小不符应被拒绝");
        assert!(matches!(wrong_size, ManifestError::ChunkSizeMismatch { index: 0, .. }));
    }
}

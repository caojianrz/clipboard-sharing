use serde::{Deserialize, Serialize};

/// 文件分片大小。必须小于 Noise 单消息上限（65535 - 16 字节标签 - 1 字节类型）。
pub const CHUNK_SIZE: usize = 60_000;

pub const KIND_JSON: u8 = 0;
pub const KIND_BLOB: u8 = 1;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FileEntry {
    /// 相对路径，始终用 '/' 分隔，且不含 ".."
    pub rel: String,
    pub size: u64,
    pub dir: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "t")]
pub enum Msg {
    Hello {
        device_id: String,
        device_name: String,
        /// 自己的监听端口。对方要靠它把「被拨入」变成「下次也能拨回来」——
        /// 本机固定端口被占用时会退到随机端口，光凭 IP 是拨不回来的。
        /// 老版本不发这个字段，缺省按 0 处理（当作不知道）。
        #[serde(default)]
        port: u16,
    },
    Text {
        id: String,
        hash: String,
        text: String,
    },
    /// 图片头，紧跟若干个 KIND_BLOB 帧，累计到 len 字节为止
    ImageHead {
        id: String,
        hash: String,
        width: u32,
        height: u32,
        len: u32,
    },
    /// 只发元数据，等对方确认后再传字节。这是「不预取」的关键。
    ///
    /// 清单一帧装不下时（大目录，成百上千个条目），改发 `FileOfferHead` +
    /// 若干 `FileOfferPart`。老版本不认识这两个新消息，收到就断连——
    /// 传大目录需要两端都升到这个版本。
    FileOffer {
        id: String,
        total: u64,
        entries: Vec<FileEntry>,
    },
    /// 超大清单的第一帧：只有总数，entries 由后面的 FileOfferPart 按序拼齐。
    FileOfferHead {
        id: String,
        total: u64,
        count: usize,
    },
    /// 清单的一部分。同一连接上按序到达，收到 count 个为止。
    FileOfferPart {
        id: String,
        entries: Vec<FileEntry>,
    },
    FileAccept {
        id: String,
    },
    FileReject {
        id: String,
    },
    /// 发起方撤回了这条提议（后来又复制了别的内容）。
    /// 和 FileReject 分开：拒绝是「用户不要」，撤回是「这份已经不新鲜了」，
    /// 两者的提示语不能混。
    FileCancel {
        id: String,
    },
    FileBegin {
        id: String,
        index: usize,
        rel: String,
        size: u64,
    },
    /// 紧跟若干个 KIND_BLOB 帧
    FileEnd {
        id: String,
        index: usize,
    },
    FileDone {
        id: String,
    },
}

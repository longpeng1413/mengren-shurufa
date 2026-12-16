//! 读与写：[`Container`] 映射并校验一个 `.qj` 文件，[`Writer`] 攒分节写出去。

mod container;
mod writer;

pub use container::Container;
pub use writer::Writer;

/// 映射由整体替换更新的只读数据文件。
///
/// # Safety
/// 使用映射期间，调用方须保证没有通过其他渠道直接修改或截断同一个文件。
/// Windows 拒绝普通写入打开。活跃映射可能阻止覆盖式改名；热更新时先卸载映射，或先将旧文件移走再安装新文件。
pub unsafe fn map_read_only(path: &std::path::Path) -> std::io::Result<memmap2::Mmap> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        const FILE_SHARE_DELETE: u32 = 4;
        options.share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE);
    }
    let file = options.open(path)?;
    // SAFETY: 同本函数的调用约定。memmap2 在 Windows 为映射保留文件句柄。
    unsafe { memmap2::Mmap::map(&file) }
}

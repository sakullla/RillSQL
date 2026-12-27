use serde::Serialize;

/// 拖放预览一次读取的硬上限：2 MB。
pub const PREVIEW_LIMIT_BYTES: u64 = 2 * 1024 * 1024;

/// read_dropped_preview 的返回：text 是按行边界截断后的文本；truncated 表示文件还有未读内容。
#[derive(Debug, Serialize)]
pub struct DroppedPreview {
    pub path: String,
    pub format: String,
    pub text: String,
    pub file_size: u64,
    pub read_bytes: u64,
    pub truncated: bool,
}

/// 读取拖放文件的前段文本用于预览：只读、限量（调用方上限与 2 MB 硬上限取小）、超限按行截断并标记。
pub async fn read_dropped_preview(path: String, limit: Option<u64>) -> Result<DroppedPreview, String> {
    crate::application::files::read_dropped_preview(path, limit).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> String {
        std::env::temp_dir()
            .join(format!("rillsql-dropped-{}-{name}", uuid::Uuid::new_v4()))
            .to_string_lossy()
            .into_owned()
    }

    #[tokio::test]
    async fn drop_previews_check_file_type_and_size() {
        {
            for name in ["orders.xlsx", "events.parquet", "notes.txt"] {
                let rejected = read_dropped_preview(temp_path(name), None).await;
                let message = rejected.unwrap_err();
                let extension = name.rsplit('.').next().unwrap();
                assert!(message.contains(&format!(".{extension}")), "{name}: {message}");
                assert!(message.contains("不支持"), "{name}: {message}");
            }
            let xlsx = read_dropped_preview(temp_path("orders.xlsx"), None).await.unwrap_err();
            assert!(xlsx.contains("导入对话框"), "{xlsx}");
            let parquet = read_dropped_preview(temp_path("events.parquet"), None).await.unwrap_err();
            assert!(!parquet.contains("导入对话框"), "{parquet}");
            let bare = read_dropped_preview(temp_path("no-extension"), None).await.unwrap_err();
            assert!(bare.contains("扩展名"), "{bare}");
        }
        {
            // "id,name\n" 8 字节 + "1,甲\n" 6 字节（甲 3 字节）+ "2,乙\n" 6 字节。
            let path = temp_path("rows.csv");
            std::fs::write(&path, "id,name\n1,甲\n2,乙\n").unwrap();
            let preview = read_dropped_preview(path.clone(), Some(12)).await.unwrap();
            assert_eq!(preview.format, "csv");
            assert_eq!(preview.read_bytes, 12);
            assert!(preview.truncated);
            // 12 字节落在“甲”的多字节序列中间：退回到上一个完整行边界。
            assert_eq!(preview.text, "id,name\n");
            std::fs::remove_file(&path).unwrap();
        }
    }

}

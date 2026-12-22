//! 本地简历文件读取：外挂文件路径，抽取纯文本，仅供大模型提示词作补充上下文。
//!
//! 支持格式：`pdf`（pdf-extract）、`docx`（zip + quick-xml 读 word/document.xml）、
//! `md` / `txt`（直读）。**图片不支持**（需要 OCR 或多模态模型，本轮不做）。
//!
//! 隐私：返回的文本只在内存中用于拼提示词，本模块**不打日志、不落库**。

use std::fs;
use std::path::Path;

/// 简历文本上限（字符数）。超出截断，防止撑爆提示词预算。
pub const RESUME_MAX_CHARS: usize = 4000;

#[derive(Debug, thiserror::Error)]
pub enum ResumeError {
    #[error("简历文件不存在")]
    NotFound,
    #[error("不支持的简历格式：{0}")]
    Unsupported(String),
    #[error("读取简历失败：{0}")]
    Io(String),
    #[error("解析简历失败：{0}")]
    Parse(String),
}

/// 读取简历文本。`path` 为空串时返回 `Ok(None)`（表示未配置简历，合法状态）。
pub fn read_resume_text(path: &str) -> Result<Option<String>, ResumeError> {
    let path = path.trim();
    if path.is_empty() {
        return Ok(None);
    }
    let p = Path::new(path);
    if !p.exists() {
        return Err(ResumeError::NotFound);
    }
    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let raw = match ext.as_str() {
        "pdf" => extract_pdf(p)?,
        "docx" => extract_docx(p)?,
        "md" | "markdown" | "txt" => fs::read_to_string(p).map_err(|e| ResumeError::Io(e.to_string()))?,
        other => return Err(ResumeError::Unsupported(other.to_string())),
    };
    let text = normalize(&raw);
    if text.is_empty() {
        return Ok(None);
    }
    Ok(Some(truncate(&text, RESUME_MAX_CHARS)))
}

fn extract_pdf(p: &Path) -> Result<String, ResumeError> {
    let bytes = fs::read(p).map_err(|e| ResumeError::Io(e.to_string()))?;
    pdf_extract::extract_text_from_mem(&bytes).map_err(|e| ResumeError::Parse(e.to_string()))
}

/// docx 是 zip 包，正文在 `word/document.xml`；段落 `<w:p>`，文本 `<w:t>`。
fn extract_docx(p: &Path) -> Result<String, ResumeError> {
    use quick_xml::events::Event;
    use quick_xml::Reader;
    use std::io::Read;

    let file = fs::File::open(p).map_err(|e| ResumeError::Io(e.to_string()))?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| ResumeError::Parse(e.to_string()))?;
    let mut entry = zip
        .by_name("word/document.xml")
        .map_err(|e| ResumeError::Parse(e.to_string()))?;
    let mut xml = String::new();
    entry
        .read_to_string(&mut xml)
        .map_err(|e| ResumeError::Parse(e.to_string()))?;

    let mut reader = Reader::from_str(&xml);
    let mut out = String::new();
    let mut in_text = false;
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) if e.name().as_ref() == b"w:t" => in_text = true,
            Ok(Event::End(e)) if e.name().as_ref() == b"w:t" => in_text = false,
            Ok(Event::End(e)) if e.name().as_ref() == b"w:p" => out.push('\n'),
            Ok(Event::Text(t)) if in_text => {
                let s = t.unescape().map_err(|e| ResumeError::Parse(e.to_string()))?;
                out.push_str(&s);
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(ResumeError::Parse(e.to_string())),
            _ => {}
        }
    }
    Ok(out)
}

/// 压缩空白：连续空行合并，行首尾去空白，避免提示词里大段留白。
fn normalize(s: &str) -> String {
    s.lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    format!("{}…", s.chars().take(max).collect::<String>())
}

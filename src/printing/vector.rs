use super::{FlowNoteLayout, Prepared, PrintSettings};
use crate::flow::{Block, FlowDocument, Inline, LinkTarget};
use std::{
    collections::HashMap,
    fmt::Write,
    fs,
    io::{Read, Seek, SeekFrom},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

fn run(command: &mut Command, directory: &Path, name: &str) -> Result<(), String> {
    let log_path = directory.join("vector-render.log");
    let log = fs::File::create(&log_path).map_err(|error| error.to_string())?;
    let mut child = command
        .creation_flags(0x08000000)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log)
        .spawn()
        .map_err(|error| format!("无法启动 {name}：{error}"))?;
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        if let Some(status) = child.try_wait().map_err(|error| error.to_string())? {
            if status.success() {
                return Ok(());
            }
            let message = fs::read_to_string(log_path).unwrap_or_default();
            return Err(format!("{name} 生成矢量打印页失败：{}", message.trim()));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("{name} 生成矢量打印页超时"));
        }
        thread::sleep(Duration::from_millis(50));
    }
}

pub(super) fn render_word(prepared: &Prepared, input: &Path, output: &Path) -> Result<(), String> {
    let input = crate::storage::dunce_path(input).map_err(|error| error.to_string())?;
    let mut command = Command::new("powershell.exe");
    command
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Sta",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(prepared.dir.path().join("print-engine.ps1"))
        .args(["-Mode", "word-pdf"])
        .env("HAYAKU_PRINT_WORD", input)
        .env("HAYAKU_PRINT_WORD_OUTPUT", output);
    run(&mut command, prepared.dir.path(), "Microsoft Word")
}

fn edge_executable() -> Result<PathBuf, String> {
    ["ProgramFiles(x86)", "ProgramFiles", "LOCALAPPDATA"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(|root| PathBuf::from(root).join("Microsoft/Edge/Application/msedge.exe"))
        .find(|path| path.is_file())
        .ok_or_else(|| "需要 Microsoft Edge 生成流式文档的矢量打印页".into())
}

pub(super) fn render_flow(
    document: &FlowDocument,
    code: bool,
    settings: &PrintSettings,
    font_size: f32,
    directory: &Path,
    output: &Path,
) -> Result<(), String> {
    let edge = edge_executable()?;
    let mut assets = HashMap::new();
    for (path, bytes) in &document.resources {
        let extension = Path::new(path)
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if matches!(
            extension.as_str(),
            "svg" | "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "avif"
        ) {
            let name = format!("print-image-{}.{extension}", assets.len());
            fs::write(directory.join(&name), bytes).map_err(|error| error.to_string())?;
            assets.insert(path.clone(), name);
        }
    }
    let paper = match settings.paper.as_str() {
        "A5" => "A5",
        "Letter" => "letter",
        "Legal" => "legal",
        _ => "A4",
    };
    let direction = if settings.landscape {
        "landscape"
    } else {
        "portrait"
    };
    let margin = settings.margin_mm.clamp(0.0, 50.0);
    let right_margin = if settings.notes {
        let notes = FlowNoteLayout::for_settings(settings);
        margin + (notes.column + notes.gap) as f32 * 25.4 / 150.0
    } else {
        margin
    };
    let mut html = format!(
        r#"<!doctype html><html><head><meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; img-src file: data:">
<style>
@page {{ size: {paper} {direction}; margin: {margin}mm {right_margin}mm {margin}mm {margin}mm; }}
html {{ font: {font_size}px/1.6 'Segoe UI', 'Microsoft YaHei', sans-serif; color: black; }}
body {{ margin: 0; overflow-wrap: anywhere; }}
pre {{ white-space: pre-wrap; overflow-wrap: anywhere; }}
blockquote {{ border-left: 2px solid #999; padding-left: 1em; margin-left: 0; }}
table {{ border-collapse: collapse; max-width: 100%; }}
td, th {{ border: 1px solid #aaa; padding: .25em .5em; overflow-wrap: anywhere; }}
h1,h2,h3,h4,h5,h6 {{ break-after: avoid; }}
img {{ max-width: 100%; max-height: 60vh; object-fit: contain; }}
.math svg {{ max-width: 100%; height: auto; }} .display-math {{ text-align: center; margin-block: .8em; }}
</style></head><body>"#
    );
    let chapter_indices: HashMap<_, _> = document
        .chapters
        .iter()
        .enumerate()
        .map(|(index, chapter)| (chapter.path.clone(), index))
        .collect();
    for (index, chapter) in document.chapters.iter().enumerate() {
        html.push_str("<section>");
        if code {
            html.push_str("<pre>");
            escape(&mut html, &chapter.raw_source);
            html.push_str("</pre>");
        } else if document.kind == "epub"
            && let Some(rewritten) = inline_svg(chapter, directory, &mut assets)?
        {
            let (content, _, _) = crate::flow::parse_xhtml_blocks_with_anchors(
                &rewritten,
                &chapter.path,
                index,
                &chapter_indices,
            );
            blocks(&mut html, &content, &assets, font_size);
        } else {
            blocks(&mut html, &chapter.blocks, &assets, font_size);
        }
        html.push_str("</section>");
    }
    html.push_str("</body></html>");
    let directory = crate::storage::dunce_path(directory).map_err(|error| error.to_string())?;
    let html_path = directory.join("vector-print.html");
    fs::write(&html_path, html).map_err(|error| error.to_string())?;
    let html_url = url::Url::from_file_path(&html_path).map_err(|()| "无法生成打印文档地址")?;
    let mut command = Command::new(&edge);
    let cli_output = directory.join("edge-cli.pdf");
    command
        .current_dir(&directory)
        .args([
            "--headless",
            "--disable-gpu",
            "--no-first-run",
            "--disable-background-networking",
            "--no-pdf-header-footer",
        ])
        .arg(format!(
            "--user-data-dir={}",
            directory.join("edge-profile").display()
        ))
        .arg(format!("--print-to-pdf={}", cli_output.display()))
        .arg(html_url.as_str());
    let cli_result =
        run(&mut command, &directory, "Microsoft Edge").and_then(|()| wait_for_pdf(&cli_output));
    if cli_result.is_ok() {
        return fs::rename(cli_output, output).map_err(|error| error.to_string());
    }

    let fallback_output = directory.join("edge-fallback.pdf");
    print_with_devtools(&edge, &directory, &html_url, &fallback_output)
        .and_then(|()| wait_for_pdf(&fallback_output))
        .map_err(|fallback| {
            format!(
                "Microsoft Edge 未能生成矢量预览。常规打印：{}。备用打印：{fallback}",
                cli_result.unwrap_err()
            )
        })?;
    fs::rename(fallback_output, output).map_err(|error| error.to_string())
}

fn print_with_devtools(
    edge: &Path,
    directory: &Path,
    html_url: &url::Url,
    output: &Path,
) -> Result<(), String> {
    let script = directory.join("print-edge-fallback.ps1");
    fs::write(
        &script,
        include_str!("../../assets/print-edge-fallback.ps1"),
    )
    .map_err(|error| error.to_string())?;
    let mut command = Command::new("powershell.exe");
    command
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(script)
        .env("HAYAKU_EDGE_EXECUTABLE", edge)
        .env("HAYAKU_EDGE_DIRECTORY", directory)
        .env("HAYAKU_EDGE_DOCUMENT", html_url.as_str())
        .env("HAYAKU_EDGE_PDF", output);
    run(&mut command, directory, "Microsoft Edge")
}

fn wait_for_pdf(path: &Path) -> Result<(), String> {
    fn finished(path: &Path) -> std::io::Result<bool> {
        let mut file = fs::File::open(path)?;
        let mut header = [0; 5];
        file.read_exact(&mut header)?;
        let tail_size = file.metadata()?.len().min(1024) as usize;
        file.seek(SeekFrom::End(-(tail_size as i64)))?;
        let mut tail = vec![0; tail_size];
        file.read_exact(&mut tail)?;
        Ok(&header == b"%PDF-" && tail.trim_ascii_end().ends_with(b"%%EOF"))
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if finished(path).unwrap_or(false) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("Edge 未写出完整的 PDF 文件".into());
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
#[test]
#[ignore = "requires Microsoft Edge"]
fn edge_fallback_writes_vector_pdf_from_unicode_directory() {
    let directory = tempfile::Builder::new()
        .prefix("矢量 预览 ")
        .tempdir()
        .unwrap();
    let directory = crate::storage::dunce_path(directory.path()).unwrap();
    let html = directory.join("文档.html");
    fs::write(&html, "<!doctype html><meta charset=utf-8><style>@page{size:A5 landscape}</style><p>Vector preview fallback</p><svg width='30' height='30'><circle cx='15' cy='15' r='10' fill='red'/></svg>").unwrap();
    let output = directory.join("备用.pdf");
    print_with_devtools(
        &edge_executable().unwrap(),
        &directory,
        &url::Url::from_file_path(html).unwrap(),
        &output,
    )
    .unwrap();
    wait_for_pdf(&output).unwrap();
    let pdf = crate::pdf::PdfDoc::open(&output).unwrap();
    let text: String = pdf
        .page_text_runs(0)
        .into_iter()
        .map(|run| run.text)
        .collect();
    assert!(text.contains("Vector preview fallback"), "{text:?}");
    assert!(pdf.page_sizes()[0][0] > pdf.page_sizes()[0][1]);
    let rendered = pdf.render_rgba(0, 1.0).unwrap();
    assert!(rendered.image_rects_px.is_empty());
    assert!(
        rendered
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[0] > 200 && pixel[1] < 40 && pixel[2] < 40)
    );
}

fn inline_svg(
    chapter: &crate::flow::FlowChapter,
    directory: &Path,
    assets: &mut HashMap<String, String>,
) -> Result<Option<String>, String> {
    let Ok(xml) = roxmltree::Document::parse(&chapter.raw_source) else {
        return Ok(None);
    };
    let mut rewritten = String::new();
    let mut offset = 0;
    for svg in xml
        .descendants()
        .filter(|node| node.has_tag_name(("http://www.w3.org/2000/svg", "svg")))
    {
        if svg.range().start < offset || svg.descendants().any(|child| child.has_tag_name("image"))
        {
            continue;
        }
        let range = svg.range();
        let fragment = &chapter.raw_source[range.clone()];
        let Some(attributes) = fragment.strip_prefix("<svg") else {
            continue;
        };
        let Some(end) = attributes.find('>') else {
            continue;
        };
        let namespace = if attributes[..end].contains("xmlns=") {
            ""
        } else {
            " xmlns=\"http://www.w3.org/2000/svg\""
        };
        let name = format!("print-inline-{}.svg", assets.len());
        fs::write(
            directory.join(&name),
            format!("<svg{namespace}{attributes}"),
        )
        .map_err(|error| error.to_string())?;
        let (key, _) = crate::flow::resolve_with_fragment(&chapter.path, &name)
            .ok_or("无法解析 EPUB 插图的打印路径")?;
        assets.insert(key, name.clone());
        rewritten.push_str(&chapter.raw_source[offset..range.start]);
        let _ = write!(rewritten, "<img src=\"{name}\"/>");
        offset = range.end;
    }
    if offset == 0 {
        return Ok(None);
    }
    rewritten.push_str(&chapter.raw_source[offset..]);
    Ok(Some(rewritten))
}

fn escape(html: &mut String, text: &str) {
    for character in text.chars() {
        match character {
            '&' => html.push_str("&amp;"),
            '<' => html.push_str("&lt;"),
            '>' => html.push_str("&gt;"),
            '"' => html.push_str("&quot;"),
            _ => html.push(character),
        }
    }
}

fn math(html: &mut String, latex: &str, display: bool, font_size: f32) {
    use latex_rust::{Dim, SvgOptions};
    if display {
        html.push_str("<div class=display-math>");
    }
    let svg = crate::math::shared_stix_font().and_then(|font| {
        let options = SvgOptions {
            font_size_pt: Dim::ratio((font_size * 75.0).round() as i64, 100),
            display,
            ..Default::default()
        };
        let latex = crate::math::sanitize_latex(latex);
        latex_rust::latex_to_svg(&latex, font, &options).ok()
    });
    if let Some(svg) = svg
        .as_deref()
        .and_then(|svg| svg.find("<svg").map(|index| &svg[index..]))
    {
        html.push_str("<span class=math>");
        html.push_str(svg);
        html.push_str("</span>");
    } else {
        escape(html, latex);
    }
    if display {
        html.push_str("</div>");
    }
}

fn inlines(html: &mut String, items: &[Inline], font_size: f32) {
    for item in items {
        match item {
            Inline::Text(text) => escape(html, text),
            Inline::Styled {
                bold,
                italic,
                strike,
                code,
                superscript,
                subscript,
                inlines: inner,
            } => {
                let tags = [
                    (bold, "b"),
                    (italic, "i"),
                    (strike, "s"),
                    (code, "code"),
                    (superscript, "sup"),
                    (subscript, "sub"),
                ];
                for (enabled, tag) in tags {
                    if *enabled {
                        let _ = write!(html, "<{tag}>");
                    }
                }
                inlines(html, inner, font_size);
                for (enabled, tag) in tags.into_iter().rev() {
                    if *enabled {
                        let _ = write!(html, "</{tag}>");
                    }
                }
            }
            Inline::Link {
                target: LinkTarget::External(link),
                inlines: inner,
            } if link.starts_with("https://") || link.starts_with("http://") => {
                html.push_str("<a href=\"");
                escape(html, link);
                html.push_str("\">");
                inlines(html, inner, font_size);
                html.push_str("</a>");
            }
            Inline::Link { inlines: inner, .. } => inlines(html, inner, font_size),
            Inline::Ruby { base, annotation } => {
                html.push_str("<ruby>");
                escape(html, base);
                html.push_str("<rt>");
                escape(html, annotation);
                html.push_str("</rt></ruby>");
            }
            Inline::InlineMath { latex } => math(html, latex, false, font_size),
            Inline::LineBreak => html.push_str("<br>"),
        }
    }
}

fn blocks(html: &mut String, items: &[Block], assets: &HashMap<String, String>, font_size: f32) {
    for item in items {
        match item {
            Block::Heading {
                level,
                inlines: inner,
                ..
            } => {
                let level = level.clamp(&1, &6);
                let _ = write!(html, "<h{level}>");
                inlines(html, inner, font_size);
                let _ = write!(html, "</h{level}>");
            }
            Block::Paragraph(inner) => {
                html.push_str("<p>");
                inlines(html, inner, font_size);
                html.push_str("</p>");
            }
            Block::Quote(inner) => {
                html.push_str("<blockquote>");
                blocks(html, inner, assets, font_size);
                html.push_str("</blockquote>");
            }
            Block::List { ordered, items } => {
                let tag = if *ordered { "ol" } else { "ul" };
                let _ = write!(html, "<{tag}>");
                for item in items {
                    html.push_str("<li>");
                    blocks(html, item, assets, font_size);
                    html.push_str("</li>");
                }
                let _ = write!(html, "</{tag}>");
            }
            Block::Code { code, .. } => {
                html.push_str("<pre><code>");
                escape(html, code);
                html.push_str("</code></pre>");
            }
            Block::Table { headers, rows } => {
                html.push_str("<table>");
                for (cells, tag) in
                    std::iter::once((headers, "th")).chain(rows.iter().map(|row| (row, "td")))
                {
                    html.push_str("<tr>");
                    for cell in cells {
                        let _ = write!(html, "<{tag}>");
                        inlines(html, cell, font_size);
                        let _ = write!(html, "</{tag}>");
                    }
                    html.push_str("</tr>");
                }
                html.push_str("</table>");
            }
            Block::Image { path, alt } => {
                if let Some(asset) = assets.get(path.as_str()) {
                    let _ = write!(html, "<img src=\"{asset}\" alt=\"");
                    escape(html, alt);
                    html.push_str("\">");
                } else {
                    escape(html, alt);
                }
            }
            Block::DisplayMath { latex } => math(html, latex, true, font_size),
            Block::Rule => html.push_str("<hr>"),
        }
    }
}

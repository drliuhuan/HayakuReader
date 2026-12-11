pub(crate) mod rich;
mod vector;

// CSS print sizes use 96 px/in and 72 pt/in: 14 px = 10.5 pt.
const DEFAULT_FLOW_PRINT_FONT_PX: f32 = 14.0;
use crate::{flow::FlowDocument, storage::Annotation};
use egui::{ColorImage, Context, TextureHandle, TextureOptions, Vec2};
use serde::{Deserialize, Serialize};
use std::os::windows::process::CommandExt;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::Duration,
};

#[derive(Clone)]
pub enum Input {
    Pdf(PathBuf),
    Word(PathBuf),
    Flow(Arc<FlowDocument>, bool),
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PrintSettings {
    pub printer: String,
    pub paper: String,
    pub landscape: bool,
    pub copies: u16,
    pub duplex: u8,
    pub color: bool,
    pub margin_mm: f32,
    pub highlights: bool,
    pub notes: bool,
    pub first_note_left: bool,
    pub range: String,
    pub output: String,
}
impl Default for PrintSettings {
    fn default() -> Self {
        Self {
            printer: String::new(),
            paper: "A4".into(),
            landscape: false,
            copies: 1,
            duplex: 0,
            color: true,
            margin_mm: 25.0,
            highlights: true,
            notes: false,
            first_note_left: false,
            range: String::new(),
            output: String::new(),
        }
    }
}

#[derive(Clone, Serialize)]
pub(crate) struct Mark {
    key: String,
    start: usize,
    end: usize,
    text: String,
    pub(crate) color: String,
    kind: String,
    pub(crate) rects: Vec<[f32; 4]>,
}
#[derive(Clone, Serialize)]
struct SourcePage {
    image: String,
    lazy: bool,
    width: f32,
    height: f32,
    marks: Vec<Mark>,
}
#[derive(Serialize)]
pub(super) struct FlowNoteLayout {
    margin: u32,
    column: u32,
    gap: u32,
}

impl FlowNoteLayout {
    fn for_settings(settings: &PrintSettings) -> Self {
        let (content_width, _, _, _) = page_dimensions(settings);
        Self {
            margin: (settings.margin_mm / 25.4 * 150.0) as u32,
            column: content_width / 4,
            gap: 24,
        }
    }
}

#[derive(Serialize)]
struct Source {
    reflow: bool,
    flow_notes: Option<FlowNoteLayout>,
    title: String,
    font_size: f32,
    pages: Vec<SourcePage>,
}
struct Prepared {
    dir: tempfile::TempDir,
    printers: Vec<String>,
    input: Input,
    title: String,
    annotations: Vec<Annotation>,
    font_size: f32,
}
enum LayoutKind {
    Pdf(PathBuf),
    Word(PathBuf),
    Flow(rich::RichLayout),
}
struct PrintLayout {
    kind: LayoutKind,
    source: Source,
    output: PathBuf,
    render_lock: Mutex<()>,
}
#[derive(Clone)]
struct Preview {
    pages: Vec<PathBuf>,
    settings: PrintSettings,
    _prepared: Arc<Prepared>,
    layout: Option<Arc<PrintLayout>>,
    sheet_sources: Vec<usize>,
    loaded: usize,
}
#[derive(Deserialize)]
struct SheetPlan {
    source_page: usize,
}

fn run_engine(
    prepared: &Prepared,
    mode: &str,
    settings: &Path,
    output: &Path,
) -> Result<(), String> {
    run_engine_range(prepared, mode, settings, output, 0, 5)
}

fn run_engine_range(
    prepared: &Prepared,
    mode: &str,
    settings: &Path,
    output: &Path,
    start: usize,
    count: usize,
) -> Result<(), String> {
    let job = if output.join("source.json").exists() {
        output.join("source.json")
    } else {
        prepared.dir.path().join("source.json")
    };
    let mut command = Command::new("powershell.exe");
    if mode == "print-pdf" {
        let converted = output.join("vector-source.pdf");
        let path = match &prepared.input {
            Input::Pdf(path) => path,
            _ => &converted,
        };
        command
            .env("HAYAKU_PRINT_PDF", crate::storage::dunce_path(path).map_err(|error| error.to_string())?)
            .env("HAYAKU_PRINT_PDFIUM", crate::pdf::library_path()?);
    }
    let result = command.creation_flags(0x08000000)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(prepared.dir.path().join("print-engine.ps1"))
        .arg("-Mode")
        .arg(mode)
        .arg("-Job")
        .arg(job)
        .arg("-Settings")
        .arg(settings)
        .arg("-OutputDirectory")
        .arg(output)
        .arg("-PageStart")
        .arg(start.to_string())
        .arg("-PageCount")
        .arg(count.to_string())
        .output()
        .map_err(|error| error.to_string())?;
    if !result.status.success() {
        return Err(String::from_utf8_lossy(&result.stderr).trim().to_owned());
    }
    Ok(())
}

fn save_image(
    dir: &Path,
    name: &str,
    width: u32,
    height: u32,
    pixels: Vec<u8>,
) -> Result<String, String> {
    let path = dir.join(name);
    image::RgbaImage::from_raw(width, height, pixels)
        .ok_or("无效页面像素")?
        .save(&path)
        .map_err(|error| error.to_string())?;
    Ok(path.to_string_lossy().into_owned())
}

fn marks_for(text: &str, index: usize, annotations: &[Annotation], code: bool) -> Vec<Mark> {
    let mut marks = Vec::new();
    for (annotation_index, annotation) in annotations.iter().enumerate() {
        if (annotation.view_mode.as_deref() == Some("code")) != code
            || annotation.kind == "bookmark"
        {
            continue;
        }
        if annotation.parts.is_empty()
            && annotation.kind == "note"
            && let Some(position) = annotation
                .position
                .as_ref()
                .filter(|position| position.index == index)
        {
            let count = text.chars().count();
            let point = ((position.fraction.clamp(0.0, 1.0) * count as f32) as usize)
                .min(count.saturating_sub(1));
            let start = text
                .chars()
                .take(point)
                .collect::<String>()
                .encode_utf16()
                .count();
            marks.push(Mark {
                key: format!("{index}-{annotation_index}-position"),
                start,
                end: start + 1,
                text: annotation.text.clone(),
                color: annotation.color.clone(),
                kind: annotation.kind.clone(),
                rects: Vec::new(),
            });
        }
        for (part_index, anchor) in annotation
            .parts
            .iter()
            .enumerate()
            .filter(|(_, anchor)| anchor.index == index)
        {
            if let Some((start_char, _)) = crate::app::locate_anchor_in_text(text, anchor) {
                let offset = text
                    .char_indices()
                    .nth(start_char)
                    .map_or(text.len(), |(offset, _)| offset);
                let start = text[..offset].encode_utf16().count();
                marks.push(Mark {
                    key: format!("{index}-{annotation_index}-{part_index}"),
                    start,
                    end: start + anchor.quote.encode_utf16().count(),
                    text: annotation.text.clone(),
                    color: annotation.color.clone(),
                    kind: annotation.kind.clone(),
                    rects: Vec::new(),
                });
            }
        }
    }
    marks
}

fn prepare(
    input: Input,
    title: String,
    annotations: Vec<Annotation>,
    font_size: f32,
) -> Result<Arc<Prepared>, String> {
    let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
    fs::write(
        dir.path().join("print-engine.ps1"),
        format!("\u{feff}{}", include_str!("../assets/print-engine.ps1")),
    )
    .map_err(|error| error.to_string())?;
    let mut prepared = Prepared {
        dir,
        input,
        title,
        annotations,
        font_size,
        printers: Vec::new(),
    };
    if run_engine(&prepared, "printers", Path::new(""), prepared.dir.path()).is_ok()
        && let Ok(printers) = crate::storage::read_json(&prepared.dir.path().join("printers.json"))
    {
        prepared.printers = printers;
    }
    Ok(Arc::new(prepared))
}

fn page_dimensions(settings: &PrintSettings) -> (u32, u32, u32, u32) {
    let (mut width, mut height) = match settings.paper.as_str() {
        "A5" => (583, 827),
        "Letter" => (850, 1100),
        "Legal" => (850, 1400),
        _ => (827, 1169),
    };
    if settings.landscape {
        std::mem::swap(&mut width, &mut height);
    }
    let margin = (settings.margin_mm / 25.4 * 150.0) as u32;
    let full_width = (width as f32 * 1.5) as u32 - 2 * margin;
    let full_height = (height as f32 * 1.5) as u32 - 2 * margin;
    let body_width = full_width
        - if settings.notes {
            (full_width as f32 * 0.25) as u32 + 24
        } else {
            0
        };
    (full_width, full_height, body_width, full_height)
}

fn fixed_page_marks(runs: &[(String, [f32; 4])], marks: &[Mark], offset: usize) -> Vec<Mark> {
    let mut result = Vec::new();
    for mark in marks {
        let mut current = offset;
        let mut rects = Vec::new();
        for (text, rect) in runs {
            let end = current + text.encode_utf16().count();
            if mark.start < end && mark.end > current {
                let length = (end - current).max(1) as f32;
                let start = mark.start.saturating_sub(current) as f32 / length;
                let stop = (mark.end.min(end) - current) as f32 / length;
                rects.push([
                    rect[0] + rect[2] * start,
                    rect[1],
                    rect[2] * (stop - start),
                    rect[3],
                ]);
            }
            current = end;
        }
        if !rects.is_empty() {
            let mut mark = mark.clone();
            mark.rects = rects;
            result.push(mark);
        }
    }
    result
}

fn build_layout(
    prepared: &Prepared,
    settings: &PrintSettings,
    output: &Path,
) -> Result<Arc<PrintLayout>, String> {
    let converted = output.join("vector-source.pdf");
    let vector_input = Input::Pdf(converted);
    let input = match &vector_input {
        Input::Pdf(path) if path.is_file() => &vector_input,
        _ => &prepared.input,
    };
    let (_, _, width, height) = page_dimensions(settings);
    let mut pages = Vec::new();
    let reflow = matches!(input, Input::Flow(..));
    let source_page = |index: usize, width: f32, height: f32, marks: Vec<Mark>| SourcePage {
        image: output
            .join(format!("source-{index:05}.png"))
            .to_string_lossy()
            .into_owned(),
        lazy: true,
        width,
        height,
        marks,
    };
    let kind = match input {
        Input::Flow(document, code) => {
            let marks = document
                .chapters
                .iter()
                .enumerate()
                .map(|(index, chapter)| {
                    marks_for(
                        &if *code {
                            chapter.raw_source.clone()
                        } else {
                            chapter.plain_text()
                        },
                        index,
                        &prepared.annotations,
                        *code,
                    )
                })
                .collect::<Vec<_>>();
            let (blocks, textures) =
                crate::app::print_flow_scenes(document, *code, width as f32, prepared.font_size);
            let rich = rich::RichLayout::paginate(blocks, textures, width, height, &marks);
            for (index, page) in rich.pages.iter().enumerate() {
                pages.push(source_page(
                    index,
                    width as f32,
                    height as f32,
                    page.marks.clone(),
                ));
            }
            LayoutKind::Flow(rich)
        }
        Input::Pdf(path) => {
            let pdf = crate::pdf::PdfDoc::open(path)?;
            let text_runs = if prepared.annotations.is_empty() {
                Vec::new()
            } else {
                (0..pdf.page_count())
                    .map(|index| {
                        pdf.page_text_runs(index)
                            .into_iter()
                            .map(|run| (run.text, run.rect_pt))
                            .collect::<Vec<_>>()
                    })
                    .collect::<Vec<_>>()
            };
            let texts: Vec<String> = text_runs
                .iter()
                .map(|runs| runs.iter().map(|(text, _)| text.as_str()).collect())
                .collect();
            let is_code = matches!(prepared.input, Input::Flow(_, true));
            let mut annotations = prepared.annotations.clone();
            if !matches!(prepared.input, Input::Pdf(_)) {
                for part in annotations.iter_mut().flat_map(|annotation| &mut annotation.parts) {
                    if texts.get(part.index).is_none_or(|text| !text.contains(&part.quote))
                        && let Some((index, _)) = texts.iter().enumerate()
                            .filter(|(_, text)| text.contains(&part.quote))
                            .min_by_key(|(index, _)| index.abs_diff(part.index))
                    {
                        part.index = index;
                    }
                }
            }
            for (index, &[width, height]) in pdf.page_sizes().iter().enumerate() {
                let marks = if text_runs.is_empty() {
                    Vec::new()
                } else {
                    fixed_page_marks(
                        &text_runs[index],
                        &marks_for(&texts[index], index, &annotations, is_code),
                        0,
                    )
                };
                pages.push(source_page(index, width, height, marks));
            }
            LayoutKind::Pdf(path.clone())
        }
        Input::Word(path) => {
            let mut marks = Vec::new();
            if !prepared.annotations.is_empty() {
                let original = crate::word::Word::open(path)?;
                let mut offset = 0;
                for index in 0..original.metadata.pages.len() {
                    let text = original
                        .text_runs(index)?
                        .iter()
                        .map(|run| run.text.as_str())
                        .collect::<String>();
                    for mut mark in marks_for(&text, index, &prepared.annotations, false) {
                        mark.start += offset;
                        mark.end += offset;
                        marks.push(mark);
                    }
                    offset += text.encode_utf16().count();
                }
            }
            let word = crate::word::Word::open(path)?;
            let mut offset = 0;
            for (index, &[width, height]) in word.metadata.pages.iter().enumerate() {
                let runs = word
                    .text_runs(index)?
                    .into_iter()
                    .map(|run| (run.text, [run.left, run.top, run.width, run.size * 1.25]))
                    .collect::<Vec<_>>();
                let page_marks = fixed_page_marks(&runs, &marks, offset);
                offset += runs
                    .iter()
                    .map(|(text, _)| text.encode_utf16().count())
                    .sum::<usize>();
                pages.push(source_page(index, width, height, page_marks));
            }
            LayoutKind::Word(path.clone())
        }
    };
    let source = Source {
        reflow,
        flow_notes: (settings.notes
            && matches!(prepared.input, Input::Flow(..))
            && matches!(input, Input::Pdf(_)))
            .then(|| FlowNoteLayout::for_settings(settings)),
        title: prepared.title.clone(),
        font_size: prepared.font_size,
        pages,
    };
    crate::storage::write_json(&output.join("source.json"), &source)
        .map_err(|error| error.to_string())?;
    Ok(Arc::new(PrintLayout {
        kind,
        source,
        output: output.to_owned(),
        render_lock: Mutex::new(()),
    }))
}

fn preview_target(page: usize, total: usize) -> usize {
    if page == 0 {
        5.min(total)
    } else {
        page.saturating_add(6).min(total)
    }
}

fn render_preview_range(preview: &Preview, start: usize, end: usize) -> Result<(), String> {
    let layout = preview.layout.as_ref().ok_or("缺少打印分页数据")?;
    let _guard = layout
        .render_lock
        .lock()
        .map_err(|error| error.to_string())?;
    render_preview_range_unlocked(preview, start, end)
}

fn render_preview_range_unlocked(
    preview: &Preview,
    start: usize,
    end: usize,
) -> Result<(), String> {
    let layout = preview.layout.as_ref().ok_or("缺少打印分页数据")?;
    let mut sources = preview.sheet_sources[start..end].to_vec();
    sources.sort_unstable();
    sources.dedup();
    sources.retain(|&index| !Path::new(&layout.source.pages[index].image).exists());
    match &layout.kind {
        LayoutKind::Flow(rich) => {
            for index in sources {
                rich.render(index)?
                    .save(&layout.source.pages[index].image)
                    .map_err(|error| error.to_string())?;
            }
        }
        LayoutKind::Pdf(path) => {
            if !sources.is_empty() {
                let pdf = crate::pdf::PdfDoc::open(path)?;
                for index in sources {
                    let page = pdf.render_rgba(index, 150.0 / 72.0)?;
                    save_image(
                        &layout.output,
                        &format!("source-{index:05}.png"),
                        page.width,
                        page.height,
                        page.rgba,
                    )?;
                }
            }
        }
        LayoutKind::Word(path) => {
            if !sources.is_empty() {
                let word = crate::word::Word::open(path)?;
                for index in sources {
                    let (width, height, rgba) = word.render_rgba(index, Some(150.0 / 72.0))?;
                    save_image(
                        &layout.output,
                        &format!("source-{index:05}.png"),
                        width,
                        height,
                        rgba,
                    )?;
                }
            }
        }
    }
    run_engine_range(
        &preview._prepared,
        "render",
        &layout.output.join("settings.json"),
        &layout.output,
        start,
        end - start,
    )
}

fn create_preview(
    prepared: Arc<Prepared>,
    settings: PrintSettings,
    output: PathBuf,
) -> Result<Preview, String> {
    fs::create_dir_all(&output).map_err(|error| error.to_string())?;
    crate::storage::write_json(&output.join("settings.json"), &settings)
        .map_err(|error| error.to_string())?;
    let layout = build_layout(&prepared, &settings, &output)?;
    run_engine(&prepared, "plan", &output.join("settings.json"), &output)?;
    let names: Vec<String> =
        crate::storage::read_json(&output.join("pages.json")).map_err(|error| error.to_string())?;
    let plan: Vec<SheetPlan> = crate::storage::read_json(&output.join("layout.json"))
        .map_err(|error| error.to_string())?;
    let preview = Preview {
        loaded: names.len().min(5),
        pages: names.iter().map(|name| output.join(name)).collect(),
        settings,
        _prepared: prepared,
        layout: Some(layout),
        sheet_sources: plan.iter().map(|sheet| sheet.source_page).collect(),
    };
    render_preview_range(&preview, 0, preview.loaded)?;
    Ok(preview)
}

fn create_vector_preview(
    prepared: Arc<Prepared>,
    settings: PrintSettings,
    output: PathBuf,
) -> Result<Preview, String> {
    fs::create_dir_all(&output).map_err(|error| error.to_string())?;
    let converted = output.join("vector-source.pdf");
    match &prepared.input {
        Input::Pdf(_) => {}
        Input::Word(path) => vector::render_word(&prepared, path, &converted)?,
        Input::Flow(document, code) => {
            vector::render_flow(document, *code, &settings, prepared.font_size, &output, &converted)?;
        }
    }
    if !matches!(prepared.input, Input::Pdf(_)) && !converted.is_file() {
        return Err("未生成矢量打印页".into());
    }
    create_preview(prepared, settings, output)
}

pub fn selected_pages(range: &str, total: usize) -> Result<Vec<usize>, String> {
    if range.trim().is_empty() {
        return Ok((0..total).collect());
    }
    let mut pages = Vec::new();
    for part in range.split(',') {
        let limits = part.trim().split('-').map(str::trim).collect::<Vec<_>>();
        let start = limits[0]
            .parse::<usize>()
            .map_err(|_| "页码格式示例：1-3,5")?;
        let end = if limits.len() == 1 {
            start
        } else if limits.len() == 2 {
            limits[1].parse::<usize>().map_err(|_| "无效结束页码")?
        } else {
            return Err("无效页码范围".into());
        };
        if start == 0 || end < start || end > total {
            return Err("页码超出预览范围".into());
        }
        for page in start - 1..end {
            if !pages.contains(&page) {
                pages.push(page);
            }
        }
    }
    Ok(pages)
}

fn export_vector_pdf(
    layout: &PrintLayout,
    settings: &PrintSettings,
    sources: &[usize],
    pages: &[usize],
) -> Result<bool, String> {
    let LayoutKind::Pdf(path) = &layout.kind else {
        return Ok(false);
    };
    if settings.output.is_empty()
        || !settings.color
        || settings.copies != 1
        || settings.duplex != 0
        || settings.notes
    {
        return Ok(false);
    }
    let selected: Vec<_> = pages.iter().map(|&index| {
        let index = sources[index];
        let marks = if settings.highlights { layout.source.pages[index].marks.as_slice() } else { &[] };
        (index, marks)
    }).collect();
    crate::pdf::PdfDoc::open(path)?.save_print_pages(&selected, Path::new(&settings.output))?;
    Ok(true)
}

pub struct PrintDialog {
    title: String,
    settings: PrintSettings,
    fixed_pages: bool,
    source_rx: mpsc::Receiver<Result<Arc<Prepared>, String>>,
    prepared: Option<Arc<Prepared>>,
    preview_rx: Option<mpsc::Receiver<Result<Preview, String>>>,
    preview: Option<Preview>,
    requested: Option<PrintSettings>,
    page: usize,
    texture: Option<(PathBuf, TextureHandle)>,
    error: Option<String>,
    print_rx: Option<mpsc::Receiver<Result<(), String>>>,
    message: String,
}

impl PrintDialog {
    pub fn new(input: Input, title: String, annotations: Vec<Annotation>) -> Self {
        let fixed_pages = !matches!(input, Input::Flow(..));
        let (tx, source_rx) = mpsc::channel();
        let source_title = title.clone();
        thread::spawn(move || {
            let _ = tx.send(prepare(
                input,
                source_title,
                annotations,
                DEFAULT_FLOW_PRINT_FONT_PX,
            ));
        });
        Self {
            title,
            settings: PrintSettings::default(),
            fixed_pages,
            source_rx,
            prepared: None,
            preview_rx: None,
            preview: None,
            requested: None,
            page: 0,
            texture: None,
            error: None,
            print_rx: None,
            message: String::new(),
        }
    }

    fn poll(&mut self, ctx: &Context) {
        if let Ok(result) = self.source_rx.try_recv() {
            match result {
                Ok(prepared) => {
                    self.settings.printer = prepared.printers.first().cloned().unwrap_or_default();
                    self.prepared = Some(prepared);
                }
                Err(error) => self.error = Some(error),
            }
        }
        if let Some(result) = self.preview_rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.preview_rx = None;
            match result {
                Ok(preview) => {
                    self.page = self.page.min(preview.pages.len().saturating_sub(1));
                    self.preview = Some(preview);
                    self.texture = None;
                }
                Err(error) => self.error = Some(error),
            }
        }
        if self.preview_rx.is_none()
            && self.requested.as_ref() != Some(&self.settings)
            && let Some(prepared) = self.prepared.clone()
        {
            let settings = self.settings.clone();
            self.requested = Some(settings.clone());
            self.error = None;
            let (tx, rx) = mpsc::channel();
            self.preview_rx = Some(rx);
            thread::spawn(move || {
                let output = prepared
                    .dir
                    .path()
                    .join(format!("preview-{}", uuid::Uuid::new_v4()));
                let result = create_vector_preview(prepared, settings, output);
                let _ = tx.send(result);
            });
        }
        if self.preview_rx.is_none()
            && self.print_rx.is_none()
            && let Some(preview) = self.preview.as_ref()
            && preview.settings == self.settings
        {
            // The initial batch is exactly five pages. Once the user advances,
            // keep the current page and its next five pages available.
            let target = preview_target(self.page, preview.pages.len());
            if target > preview.loaded {
                let mut preview = preview.clone();
                let (tx, rx) = mpsc::channel();
                self.preview_rx = Some(rx);
                thread::spawn(move || {
                    let result = render_preview_range(&preview, preview.loaded, target).map(|()| {
                        preview.loaded = target;
                        preview
                    });
                    let _ = tx.send(result);
                });
            }
        }
        if let Some(result) = self.print_rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.print_rx = None;
            match result {
                Ok(()) => self.message = "打印任务已提交。".into(),
                Err(error) => self.error = Some(error),
            }
        }
        if self.prepared.is_none() || self.preview_rx.is_some() || self.print_rx.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    pub fn show(&mut self, ctx: &Context) -> bool {
        self.poll(ctx);
        let mut open = true;
        let mut print = false;
        let dialog_size = (ctx.content_rect().size() - Vec2::new(48.0, 96.0))
            .min(Vec2::new(1040.0, 760.0))
            .max(Vec2::new(280.0, 220.0));
        egui::Window::new(egui::RichText::new("打印").size(16.0))
            .id(egui::Id::unique("print_dialog"))
            .open(&mut open)
            .collapsible(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .fixed_size(dialog_size)
            .show(ctx, |ui| {
                let size = ui.available_size();
                let settings_width = (size.x * 0.38).clamp(220.0, 330.0).min(size.x * 0.55);
                let preview_width =
                    (size.x - settings_width - ui.spacing().item_spacing.x * 2.0 - 6.0).max(80.0);
                ui.set_min_size(size);
                ui.horizontal_top(|ui| {
                    ui.allocate_ui_with_layout(
                        Vec2::new(settings_width, size.y),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.set_width(settings_width);
                            egui::ScrollArea::vertical()
                                .id_salt("print_settings_scroll")
                                .max_height(size.y)
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    ui.set_width(settings_width);
                                    ui.add(egui::Label::new(&self.title).truncate())
                                        .on_hover_text(&self.title);
                                    let control_width = (settings_width - 90.0).max(80.0);
                                    egui::Grid::new("print_controls").num_columns(2).show(
                                        ui,
                                        |ui| {
                                            ui.label("打印机");
                                            egui::ComboBox::from_id_salt("printer")
                                                .width(control_width)
                                                .truncate()
                                                .selected_text(
                                                    if self.settings.printer.is_empty() {
                                                        "未安装打印机"
                                                    } else {
                                                        &self.settings.printer
                                                    },
                                                )
                                                .show_ui(ui, |ui| {
                                                    if let Some(prepared) = &self.prepared {
                                                        for printer in &prepared.printers {
                                                            ui.selectable_value(
                                                                &mut self.settings.printer,
                                                                printer.clone(),
                                                                printer,
                                                            );
                                                        }
                                                    }
                                                });
                                            ui.end_row();
                                            if self.fixed_pages {
                                                ui.label("纸张 / 方向");
                                                ui.label("使用文档页面设置");
                                                ui.end_row();
                                            } else {
                                                ui.label("纸张");
                                                egui::ComboBox::from_id_salt("paper")
                                                    .width(control_width)
                                                    .truncate()
                                                    .selected_text(&self.settings.paper)
                                                    .show_ui(ui, |ui| {
                                                        for paper in ["A4", "A5", "Letter", "Legal"] {
                                                            ui.selectable_value(
                                                                &mut self.settings.paper,
                                                                paper.into(),
                                                                paper,
                                                            );
                                                        }
                                                    });
                                                ui.end_row();
                                                ui.label("方向");
                                                ui.horizontal(|ui| {
                                                    ui.selectable_value(
                                                        &mut self.settings.landscape,
                                                        false,
                                                        "纵向",
                                                    );
                                                    ui.selectable_value(
                                                        &mut self.settings.landscape,
                                                        true,
                                                        "横向",
                                                    );
                                                });
                                                ui.end_row();
                                            }
                                            ui.label("份数");
                                            ui.add(
                                                egui::DragValue::new(&mut self.settings.copies)
                                                    .range(1..=99),
                                            );
                                            ui.end_row();
                                            ui.label("页边距");
                                            if self.fixed_pages {
                                                ui.label("使用文档原始页边距");
                                            } else {
                                                ui.add(
                                                    egui::DragValue::new(&mut self.settings.margin_mm)
                                                        .range(5.0..=30.0)
                                                        .suffix(" mm"),
                                                );
                                            }
                                            ui.end_row();
                                            ui.label("颜色");
                                            ui.checkbox(&mut self.settings.color, "彩色");
                                            ui.end_row();
                                            ui.label("双面");
                                            egui::ComboBox::from_id_salt("duplex")
                                                .width(control_width)
                                                .truncate()
                                                .selected_text(
                                                    ["单面", "长边翻页", "短边翻页"]
                                                        [self.settings.duplex as usize],
                                                )
                                                .show_ui(ui, |ui| {
                                                    for (value, name) in [
                                                        (0, "单面"),
                                                        (1, "长边翻页"),
                                                        (2, "短边翻页"),
                                                    ] {
                                                        ui.selectable_value(
                                                            &mut self.settings.duplex,
                                                            value,
                                                            name,
                                                        );
                                                    }
                                                });
                                            ui.end_row();
                                            ui.label("页码范围");
                                            ui.add(
                                                egui::TextEdit::singleline(
                                                    &mut self.settings.range,
                                                )
                                                .hint_text("全部 / 1-3,5")
                                                .desired_width(control_width),
                                            );
                                            ui.end_row();
                                        },
                                    );
                                    ui.separator();
                                    ui.label("打印内容");
                                    ui.checkbox(&mut self.settings.highlights, "高亮");
                                    let notes = ui.checkbox(&mut self.settings.notes, "笔记");
                                    if self.fixed_pages {
                                        notes.on_hover_text("在原纸张上缩放完整页面，为旁注留出空间；保留原文档分页。");
                                    }
                                    ui.add_enabled_ui(self.settings.notes, |ui| {
                                        ui.horizontal(|ui| {
                                            ui.label("首页笔记栏");
                                            ui.selectable_value(
                                                &mut self.settings.first_note_left,
                                                true,
                                                "左侧",
                                            );
                                            ui.selectable_value(
                                                &mut self.settings.first_note_left,
                                                false,
                                                "右侧",
                                            );
                                        });
                                        if self.settings.duplex != 0 {
                                            ui.small("后续输出页的笔记栏左右交替。");
                                        }
                                    });
                                    ui.separator();
                                    let ready = self.preview.as_ref().is_some_and(|preview| {
                                        preview.settings == self.settings
                                            && !preview.pages.is_empty()
                                    });
                                    if ui
                                        .add_enabled(
                                            ready
                                                && self.preview_rx.is_none()
                                                && self.print_rx.is_none()
                                                && !self.settings.printer.is_empty(),
                                            egui::Button::new("打印"),
                                        )
                                        .clicked()
                                    {
                                        print = true;
                                    }
                                    if self.prepared.is_none() {
                                        ui.spinner();
                                        ui.label("正在准备文档…");
                                    } else if self.preview_rx.is_some() {
                                        ui.spinner();
                                        ui.label("正在更新打印预览…");
                                    }
                                    if !self.message.is_empty() {
                                        ui.label(&self.message);
                                    }
                                    if let Some(error) = &self.error {
                                        ui.colored_label(egui::Color32::RED, error);
                                    }
                                });
                        },
                    );
                    ui.separator();
                    ui.allocate_ui_with_layout(
                        Vec2::new(preview_width, size.y),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.set_width(preview_width);
                            ui.horizontal(|ui| {
                                if ui.button("上一页").clicked() {
                                    self.page = self.page.saturating_sub(1);
                                }
                                let count = self
                                    .preview
                                    .as_ref()
                                    .map_or(0, |preview| preview.pages.len());
                                ui.label(format!(
                                    "{} / {}",
                                    if count == 0 { 0 } else { self.page + 1 },
                                    count
                                ));
                                if ui.button("下一页").clicked() {
                                    self.page = (self.page + 1).min(count.saturating_sub(1));
                                }
                            });
                            if let Some(path) = self
                                .preview
                                .as_ref()
                                .and_then(|preview| preview.pages.get(self.page))
                            {
                                if self
                                    .texture
                                    .as_ref()
                                    .is_some_and(|(loaded, _)| loaded != path)
                                {
                                    self.texture = None;
                                }
                                if self.texture.is_none()
                                    && let Ok(image) = image::open(path)
                                {
                                    let rgba = image.into_rgba8();
                                    let texture = ctx.load_texture(
                                        "print_preview",
                                        ColorImage::from_rgba_unmultiplied(
                                            [rgba.width() as usize, rgba.height() as usize],
                                            rgba.as_raw(),
                                        ),
                                        TextureOptions::LINEAR,
                                    );
                                    self.texture = Some((path.clone(), texture));
                                }
                                if let Some((_, texture)) = &self.texture {
                                    let size = texture.size_vec2();
                                    let available = ui.available_size().max(Vec2::splat(1.0));
                                    let scale =
                                        (available.x / size.x).min(available.y / size.y).min(1.0);
                                    ui.image((texture.id(), size * scale));
                                } else {
                                    ui.spinner();
                                    ui.label("正在生成当前页及后续预览…");
                                }
                            }
                        },
                    );
                });
            });
        if print && let Some(preview) = &self.preview {
            match selected_pages(&self.settings.range, preview.pages.len()) {
                Err(error) => self.error = Some(error),
                Ok(_) => {
                    let mut settings = self.settings.clone();
                    if settings
                        .printer
                        .to_ascii_lowercase()
                        .contains("print to pdf")
                    {
                        if let Some(path) = rfd::FileDialog::new()
                            .add_filter("PDF", &["pdf"])
                            .set_file_name("document.pdf")
                            .save_file()
                        {
                            settings.output = path.to_string_lossy().into_owned();
                        } else {
                            return open;
                        }
                    }
                    if let Some(directory) = preview
                        .pages
                        .first()
                        .and_then(|path| path.parent())
                        .map(Path::to_owned)
                    {
                        let prepared = Arc::clone(&preview._prepared);
                        let preview = preview.clone();
                        let (tx, rx) = mpsc::channel();
                        self.print_rx = Some(rx);
                        thread::spawn(move || {
                            let path = directory.join("print-settings.json");
                            let result = (|| {
                                crate::storage::write_json(&path, &settings)
                                    .map_err(|error| error.to_string())?;
                                let layout = preview.layout.as_ref().ok_or("缺少打印布局")?;
                                let pages = selected_pages(&settings.range, preview.pages.len())?;
                                if export_vector_pdf(layout, &settings, &preview.sheet_sources, &pages)? {
                                    return Ok(());
                                }
                                let _guard = layout
                                    .render_lock
                                    .lock()
                                    .map_err(|error| error.to_string())?;
                                if !matches!(layout.kind, LayoutKind::Pdf(_)) {
                                    return Err("缺少矢量打印页".into());
                                }
                                run_engine(&prepared, "print-pdf", &path, &directory)
                            })();
                            let _ = tx.send(result);
                        });
                    }
                }
            }
        }
        open
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    static VIRTUAL_PRINTER: Mutex<()> = Mutex::new(());
    fn wait_for_pdf_pages(path: &Path, expected: usize) {
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        loop {
            if let Ok(pdf) = crate::pdf::PdfDoc::open(path)
                && pdf.page_count() == expected
            {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "virtual printer did not finish writing a readable {expected}-page PDF"
            );
            thread::sleep(Duration::from_millis(100));
        }
    }

    #[test]
    fn long_cjk_epub_does_not_change_the_first_paragraph_when_font_atlas_rebuilds() {
        use crate::flow::{Block, Inline};
        let text = "中国古典文学阅读验证：汉字、标点与假名不应在排版后变成其他字符。";
        let baseline = crate::flow::parse_markdown_document(text, None);
        let mut document = baseline.clone();
        document.kind = "epub";
        let characters = (0x4e00..0x6e00)
            .filter_map(char::from_u32)
            .collect::<Vec<_>>();
        for chunk in characters.chunks(80) {
            document.chapters[0]
                .blocks
                .push(Block::Paragraph(vec![Inline::Text(chunk.iter().collect())]));
        }
        document.chapters[0]
            .blocks
            .push(Block::Paragraph(vec![Inline::Text(text.into())]));
        let (blocks, textures) = crate::app::print_flow_scenes(&baseline, false, 700.0, 19.0);
        let crop_height = blocks[0].height.ceil() as u32;
        let expected = rich::RichLayout::paginate(blocks, textures, 700, 1000, &[Vec::new()])
            .render(0)
            .unwrap();
        let (blocks, textures) = crate::app::print_flow_scenes(&document, false, 700.0, 19.0);
        let actual = rich::RichLayout::paginate(blocks, textures, 700, 1000, &[Vec::new()])
            .render(0)
            .unwrap();
        assert!(
            image::imageops::crop_imm(&actual, 0, 0, 700, crop_height).to_image()
                == image::imageops::crop_imm(&expected, 0, 0, 700, crop_height).to_image(),
            "laying out later CJK chapters must not overwrite the first paragraph's glyphs"
        );
    }
    fn png_count(path: &Path, prefix: &str) -> usize {
        fs::read_dir(path)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                name.starts_with(prefix) && name.ends_with(".png")
            })
            .count()
    }

    #[test]
    fn rich_flow_reflows_notes_and_renders_images_math_ruby_and_markdown_styles() {
        use crate::flow::{Block, Inline};
        let mut document = crate::flow::parse_markdown_document(
            "# Print heading\n\nNormal **bold** and *italic*, ~~strike~~, `code`, [link](https://example.org).\n\nInline $x^2+1$ formula.\n\n$$\\frac{a}{b}=\\sqrt{x}$$\n\n- First list item\n- Second list item\n\n| Name | Value |\n| --- | --- |\n| Alpha | 12 |\n\n```rust\nlet value = 42;\n```",
            None,
        );
        let (blocks, _, _) = crate::flow::parse_xhtml_blocks_with_anchors(
            "<html><body><p><ruby>漢字<rt>かんじ</rt></ruby> and EPUB <b>strong</b> <i>italic</i></p><p><math><mfrac><mi>a</mi><mi>b</mi></mfrac></math></p></body></html>",
            "chapter.xhtml",
            0,
            &std::collections::HashMap::new(),
        );
        document.chapters[0].blocks.extend(blocks);
        let mut encoded = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            160,
            80,
            image::Rgba([230, 20, 35, 255]),
        ))
        .write_to(&mut encoded, image::ImageFormat::Png)
        .unwrap();
        document
            .resources
            .insert("picture.png".into(), encoded.into_inner());
        document.chapters[0].blocks.push(Block::Image {
            path: "picture.png".into(),
            alt: "illustration".into(),
        });
        assert!(document.chapters[0].blocks.iter().any(|block|matches!(block,Block::Paragraph(inlines) if inlines.iter().any(|inline|matches!(inline,Inline::Ruby{..})))));
        let prepared = prepare(
            Input::Flow(Arc::new(document), false),
            "rich".into(),
            Vec::new(),
            19.0,
        )
        .unwrap();
        let normal_settings = PrintSettings::default();
        let normal_dir = prepared.dir.path().join("normal");
        fs::create_dir(&normal_dir).unwrap();
        let normal = build_layout(&prepared, &normal_settings, &normal_dir).unwrap();
        let note_settings = PrintSettings {
            notes: true,
            ..Default::default()
        };
        let note_dir = prepared.dir.path().join("notes");
        fs::create_dir(&note_dir).unwrap();
        let narrow = build_layout(&prepared, &note_settings, &note_dir).unwrap();
        let (LayoutKind::Flow(wide), LayoutKind::Flow(narrow)) = (&normal.kind, &narrow.kind)
        else {
            panic!("flow layout expected")
        };
        assert!(narrow.width < wide.width);
        assert_eq!(narrow.height, wide.height);
        let first_height = |rich: &rich::RichLayout| {
            rich.blocks
                .iter()
                .flat_map(|block| &block.glyphs)
                .next()
                .unwrap()
                .2
                .height()
        };
        assert!(
            (first_height(wide) - first_height(narrow)).abs() < 0.1,
            "notes must rewrap, not shrink fonts"
        );
        assert!(
            wide.textures.len() >= 4,
            "font, formula and illustration textures must be retained"
        );
        let mut red = 0;
        let mut ink = 0;
        for page in 0..wide.pages.len() {
            let bitmap = wide.render(page).unwrap();
            red += bitmap
                .pixels()
                .filter(|pixel| pixel[0] > 180 && pixel[1] < 80 && pixel[2] < 100)
                .count();
            ink += bitmap
                .pixels()
                .filter(|pixel| pixel[0] < 150 && pixel[1] < 150 && pixel[2] < 150)
                .count();
            if page == 0 {
                bitmap.save("target/print-rich-verification.png").unwrap();
            }
        }
        assert!(red > 10000, "embedded image must appear in print pixels");
        assert!(
            ink > 5000,
            "text, formula and ruby must produce visible ink"
        );
    }

    #[test]
    fn preview_creates_only_first_five_pages_then_the_requested_lookahead() {
        let document = crate::flow::parse_markdown_document(
            &"A long printable paragraph containing reflowable text.\n\n".repeat(400),
            None,
        );
        let prepared = prepare(
            Input::Flow(Arc::new(document), false),
            "lazy".into(),
            Vec::new(),
            19.0,
        )
        .unwrap();
        let output = prepared.dir.path().join("lazy");
        let mut preview = create_preview(
            Arc::clone(&prepared),
            PrintSettings::default(),
            output.clone(),
        )
        .unwrap();
        assert!(preview.pages.len() > 10);
        assert_eq!(preview.loaded, 5);
        assert_eq!(png_count(&output, "page-"), 5);
        assert_eq!(png_count(&output, "source-"), 5);
        let target = preview_target(4, preview.pages.len());
        assert_eq!(target, 10);
        render_preview_range(&preview, preview.loaded, target).unwrap();
        preview.loaded = target;
        assert_eq!(png_count(&output, "page-"), 10);
        assert_eq!(png_count(&output, "source-"), 10);
        assert!(!preview.pages[10].exists());
        assert_eq!(preview_target(5, preview.pages.len()), 11);
    }

    fn pdf_fixture(path: &Path, count: usize) {
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
            format!(
                "<< /Type /Pages /Count {count} /Kids [{}] >>",
                (0..count)
                    .map(|index| format!("{} 0 R", 4 + index * 2))
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        ];
        for index in 0..count {
            let (width, height) = if index % 2 == 0 { (595, 842) } else { (842, 595) };
            objects.push(format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width} {height}] /Resources << /Font << /F1 3 0 R >> >> /Contents {} 0 R >>",5+index*2));
            let text = format!("BT /F1 18 Tf 72 500 Td (Preview page {}) Tj ET", index + 1);
            objects.push(format!(
                "<< /Length {} >>\nstream\n{text}\nendstream",
                text.len()
            ));
        }
        let mut pdf = String::from("%PDF-1.4\n");
        let mut offsets = vec![0];
        for (index, object) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.push_str(&format!("{} 0 obj\n{object}\nendobj\n", index + 1));
        }
        let xref = pdf.len();
        pdf.push_str(&format!(
            "xref\n0 {}\n0000000000 65535 f \n",
            objects.len() + 1
        ));
        for offset in offsets.iter().skip(1) {
            pdf.push_str(&format!("{offset:010} 00000 n \n"));
        }
        pdf.push_str(&format!(
            "trailer << /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        ));
        fs::write(path, pdf).unwrap();
    }

    #[test]
    fn pdf_keeps_page_geometry_and_does_not_rasterize_pages_beyond_preview_batch() {
        let fixture = tempfile::tempdir().unwrap();
        let pdf = fixture.path().join("eight-pages.pdf");
        pdf_fixture(&pdf, 8);
        let annotation = Annotation {
            kind: "note".into(),
            color: "green".into(),
            text: "Print note for page eight".into(),
            parts: vec![crate::storage::Anchor {
                index: 7,
                quote: "Preview page 8".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let prepared = prepare(Input::Pdf(pdf), "PDF".into(), vec![annotation], 19.0).unwrap();
        assert_eq!(png_count(prepared.dir.path(), "source-"), 0);
        let output = prepared.dir.path().join("pdf-notes");
        let settings = PrintSettings {
            notes: true,
            ..Default::default()
        };
        let preview =
            create_preview(Arc::clone(&prepared), settings.clone(), output.clone()).unwrap();
        assert_eq!(preview.pages.len(), 8);
        assert_eq!(png_count(&output, "source-"), 5);
        assert_eq!(png_count(&output, "page-"), 5);
        let layout = preview.layout.as_ref().unwrap();
        assert!(!layout.source.reflow);
        assert_eq!(
            (layout.source.pages[0].width, layout.source.pages[0].height),
            (595.0, 842.0)
        );
        let metadata: serde_json::Value =
            crate::storage::read_json(&output.join("layout.json")).unwrap();
        assert_eq!(metadata[0]["reflow"], false);
        assert_eq!(metadata[0]["body_width"], 1240);
        assert_eq!(metadata[1]["body_width"], 1754);
        assert_eq!(metadata[1]["content_y"], 0);
        let vector_output = output.join("vector-pages.pdf");
        let vector_settings = PrintSettings {
            notes: false,
            output: vector_output.to_string_lossy().into_owned(),
            ..settings.clone()
        };
        assert!(export_vector_pdf(layout, &vector_settings, &preview.sheet_sources, &[7, 5]).unwrap());
        let vector_pdf = crate::pdf::PdfDoc::open(&vector_output).unwrap();
        assert_eq!(vector_pdf.page_sizes(), &[[842.0, 595.0], [842.0, 595.0]]);
        for (index, number) in [8, 6].into_iter().enumerate() {
            let text: String = vector_pdf.page_text_runs(index).into_iter().map(|run| run.text).collect();
            assert!(text.contains(&format!("Preview page {number}")));
        }
        if prepared
            .printers
            .iter()
            .any(|printer| printer == "Microsoft Print to PDF")
        {
            let _printer = VIRTUAL_PRINTER.lock().unwrap();
            let printed = output.join("unpreviewed-pages.pdf");
            let print_settings = PrintSettings {
                printer: "Microsoft Print to PDF".into(),
                range: "6-8".into(),
                output: printed.to_string_lossy().into_owned(),
                ..settings
            };
            let settings_file = output.join("print-settings.json");
            crate::storage::write_json(&settings_file, &print_settings).unwrap();
            run_engine(&prepared, "print-pdf", &settings_file, &output).unwrap();
            wait_for_pdf_pages(&printed, 3);
            assert_eq!(png_count(&output, "source-"), 5);
            let result = crate::pdf::PdfDoc::open(&printed).unwrap();
            let note: String = result.page_text_runs(2).into_iter().map(|run| run.text).collect();
            assert!(note.contains("Print note for"), "{note:?}");
            assert!(note.contains("Preview page 8"), "{note:?}");
            assert!(result.render_rgba(0, 1.0).unwrap().image_rects_px.is_empty());
            for ([width, height], (expected_width, expected_height)) in result
                .page_sizes()
                .iter()
                .zip([(842.0, 595.0), (595.0, 842.0), (842.0, 595.0)])
            {
                assert!((width - expected_width).abs() < 3.0);
                assert!((height - expected_height).abs() < 3.0);
            }
        }
    }
    #[test]
    fn word_preserves_document_geometry_and_margins_with_notes() {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("reflow.docx");
        word_fixture(&path, false);
        let prepared = prepare(Input::Word(path.clone()), "Word".into(), Vec::new(), 19.0).unwrap();
        let wide_dir = prepared.dir.path().join("word-wide");
        fs::create_dir(&wide_dir).unwrap();
        let narrow_dir = prepared.dir.path().join("word-narrow");
        fs::create_dir(&narrow_dir).unwrap();
        let wide_settings = PrintSettings::default();
        let narrow_settings = PrintSettings {
            notes: true,
            paper: "A5".into(),
            landscape: true,
            margin_mm: 30.0,
            ..Default::default()
        };
        let wide = build_layout(&prepared, &wide_settings, &wide_dir).unwrap();
        let narrow = build_layout(&prepared, &narrow_settings, &narrow_dir).unwrap();
        assert!(!wide.source.reflow && !narrow.source.reflow);
        let original = crate::word::Word::open(&path).unwrap();
        assert_eq!(original.metadata.pages[0], [792.0, 612.0]);
        assert_eq!(wide.source.pages.len(), original.metadata.pages.len());
        assert_eq!(narrow.source.pages.len(), original.metadata.pages.len());
        for (page, size) in narrow.source.pages.iter().zip(&original.metadata.pages) {
            assert_eq!([page.width, page.height], *size);
        }
        let first_run = &original.text_runs(0).unwrap()[0];
        assert!(first_run.left >= 72.0);
        assert!((first_run.top - 54.0).abs() < 3.0, "top: {}", first_run.top);
        assert_eq!(png_count(&wide_dir, "source-"), 0);
        assert_eq!(png_count(&narrow_dir, "source-"), 0);
    }

    fn word_fixture(path: &Path, vector_shape: bool) {
        use std::io::Write;
        let mut zip = zip::ZipWriter::new(fs::File::create(path).unwrap());
        let options = zip::write::SimpleFileOptions::default();
        for (name, contents) in [
            (
                "[Content_Types].xml",
                r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#,
            ),
            (
                "_rels/.rels",
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#,
            ),
        ] {
            zip.start_file(name, options).unwrap();
            zip.write_all(contents.as_bytes()).unwrap();
        }
        let paragraphs=(0..100).map(|index|format!("<w:p><w:r><w:rPr><w:sz w:val=\"24\"/></w:rPr><w:t>Paragraph {index:03}: Word text is rewrapped at its original font size when a notes column is enabled. Additional text verifies that the narrower column creates more lines without scaling the type. The next sentence keeps pagination measurable at different page margins.</w:t></w:r></w:p>")).collect::<String>();
        let shape = if vector_shape { r##"<w:p><w:r><w:pict><v:rect xmlns:v="urn:schemas-microsoft-com:vml" id="TestBox" style="width:120pt;height:40pt" fillcolor="#ff0000" stroked="f"/></w:pict></w:r></w:p>"## } else { "" };
        zip.start_file("word/document.xml", options).unwrap();
        write!(zip,"<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body>{shape}{paragraphs}<w:sectPr><w:pgSz w:w=\"15840\" w:h=\"12240\" w:orient=\"landscape\"/><w:pgMar w:left=\"1440\" w:right=\"720\" w:top=\"1080\" w:bottom=\"1440\"/></w:sectPr></w:body></w:document>").unwrap();
        zip.finish().unwrap();
    }

    #[test]
    #[ignore = "requires locally installed Microsoft Word, Edge, and an optional printer driver"]
    fn vector_print_word_markdown_and_epub() {
        use std::io::Write;
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path();
        let word = path.join("sample.docx");
        word_fixture(&word, true);
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="120" height="50" viewBox="0 0 120 50"><path fill="red" d="M0 0h120v50H0z"/></svg>"#;
        fs::write(path.join("shape.svg"), svg).unwrap();
        let markdown = path.join("sample.md");
        fs::write(&markdown, "# Markdown vector print\n\n![shape](shape.svg)\n").unwrap();
        let epub = path.join("sample.epub");
        let mut zip = zip::ZipWriter::new(fs::File::create(&epub).unwrap());
        for (name, contents) in [
            ("META-INF/container.xml", r#"<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="package.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#),
            ("package.opf", r#"<package xmlns="http://www.idpf.org/2007/opf" version="3.0"><manifest><item id="chapter" href="chapter.xhtml" media-type="application/xhtml+xml"/><item id="shape" href="shape.svg" media-type="image/svg+xml"/></manifest><spine><itemref idref="chapter"/></spine></package>"#),
            ("chapter.xhtml", r#"<html xmlns="http://www.w3.org/1999/xhtml"><body><p>EPUB vector print</p><img src="shape.svg" alt="shape"/></body></html>"#),
            ("shape.svg", svg),
        ] {
            zip.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(contents.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
        for (input, text) in [
            (Input::Word(word), "Paragraph 000"),
            (Input::Flow(Arc::new(crate::flow::open_markdown(&markdown).unwrap()), false), "Markdown vector print"),
            (Input::Flow(Arc::new(crate::flow::open_epub(&epub).unwrap()), false), "EPUB vector print"),
        ] {
            let word = matches!(input, Input::Word(_));
            let prepared = prepare(input, text.into(), Vec::new(), 18.0).unwrap();
            let directory = prepared.dir.path().join("vector-preview");
            let output = directory.join("vector-output.pdf");
            let settings = PrintSettings {
                printer: "Microsoft Print to PDF".into(),
                range: "1".into(),
                output: output.to_string_lossy().into_owned(),
                ..Default::default()
            };
            let preview = create_vector_preview(prepared.clone(), settings.clone(), directory.clone()).unwrap();
            let layout = preview.layout.as_ref().unwrap();
            assert!(export_vector_pdf(layout, &settings, &preview.sheet_sources, &[0]).unwrap());
            let pdf = crate::pdf::PdfDoc::open(&output).unwrap();
            let printed: String = pdf.page_text_runs(0).into_iter().map(|run| run.text).collect();
            assert!(printed.contains(text), "{printed:?}");
            let page = pdf.render_rgba(0, 1.0).unwrap();
            assert!(page.image_rects_px.is_empty(), "{text} contains a bitmap");
            if word {
                assert_eq!(pdf.page_sizes()[0], [792.0, 612.0]);
            }
            assert!(
                page.rgba.as_chunks::<4>().0.iter()
                    .any(|pixel| pixel[0] > 200 && pixel[1] < 40 && pixel[2] < 40),
                "missing vector image in {text}"
            );
            if let Some(printer) = std::env::var_os("HAYAKU_TEST_PRINTER") {
                let prn = directory.join("driver.prn");
                let settings_path = directory.join("driver-settings.json");
                let settings = PrintSettings {
                    printer: printer.to_string_lossy().into_owned(),
                    output: prn.to_string_lossy().into_owned(),
                    ..settings
                };
                crate::storage::write_json(&settings_path, &settings).unwrap();
                run_engine(&prepared, "print-pdf", &settings_path, &directory).unwrap();
                assert!(fs::metadata(prn).unwrap().len() > 0, "printer driver produced no data for {text}");
            }
        }
    }

    #[test]
    fn print_window_reserves_height_for_controls_and_preview_with_long_printer_names() {
        fn inspect(
            shape: &egui::Shape,
            clip: egui::Rect,
            texture: egui::TextureId,
            labels: &mut Vec<String>,
            images: &mut Vec<egui::Rect>,
        ) {
            match shape {
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        inspect(shape, clip, texture, labels, images);
                    }
                }
                egui::Shape::Text(text) => {
                    let bounds = egui::Rect::from_min_size(text.pos, text.galley.size());
                    if clip.contains_rect(bounds) {
                        labels.push(text.galley.job.text.clone());
                    }
                }
                egui::Shape::Rect(rect) if rect.fill_texture_id() == texture => {
                    images.push(rect.rect.intersect(clip));
                }
                egui::Shape::Mesh(mesh) if mesh.texture_id == texture => {
                    images.push(mesh.calc_bounds().intersect(clip))
                }
                _ => {}
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let page = dir.path().join("sample.png");
        image::RgbaImage::from_pixel(827, 1169, image::Rgba([255, 255, 255, 255]))
            .save(&page)
            .unwrap();
        let printer = "MFP-M233sdw (HP LaserJet MFP M233sdw) - Long Printer Name".to_owned();
        let prepared = Arc::new(Prepared {
            dir,
            printers: vec![printer.clone()],
            title: "fixture".into(),
            font_size: 19.0,
            annotations: Vec::new(),
            input: Input::Flow(
                Arc::new(crate::flow::parse_markdown_document("fixture", None)),
                false,
            ),
        });
        let settings = PrintSettings {
            printer,
            ..Default::default()
        };
        let (_, source_rx) = mpsc::channel();
        let mut dialog = PrintDialog {
            title: "很长的文档标题".repeat(20),
            settings: settings.clone(),
            fixed_pages: false,
            source_rx,
            prepared: Some(Arc::clone(&prepared)),
            preview_rx: None,
            preview: Some(Preview {
                pages: vec![page],
                settings: settings.clone(),
                _prepared: prepared,
                layout: None,
                sheet_sources: vec![0],
                loaded: 1,
            }),
            requested: Some(settings),
            page: 0,
            texture: None,
            error: None,
            print_rx: None,
            message: String::new(),
        };
        for scale in [0.5, 1.0, 1.5, 2.0] {
            let ctx = Context::default();
            ctx.set_zoom_factor(scale);
            for theme in [egui::Theme::Light, egui::Theme::Dark] {
                ctx.style_mut_of(theme, |style| {
                    for font in style.text_styles.values_mut() {
                        font.size = 18.0;
                    }
                    style.spacing.interact_size.y = 28.0;
                    style.spacing.item_spacing.y = 7.0;
                });
            }
            for _ in 0..4 {
                let frame = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            Vec2::new(1200.0, 900.0) / scale,
                        )),
                        ..Default::default()
                    },
                    |ui| {
                        dialog.show(ui.ctx());
                    },
                );
                frame.drop_without_applying_deltas();
            }
            let frame = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(1200.0, 900.0) / scale,
                    )),
                    ..Default::default()
                },
                |ui| {
                    dialog.show(ui.ctx());
                },
            );
            let texture = dialog.texture.as_ref().unwrap().1.id();
            let mut labels = Vec::new();
            let mut images = Vec::new();
            for shape in &frame.shapes {
                inspect(
                    &shape.shape,
                    shape.clip_rect,
                    texture,
                    &mut labels,
                    &mut images,
                );
            }
            for label in ["纸张", "方向", "份数"] {
                assert!(
                    labels.iter().any(|text| text == label),
                    "{label} clipped at {scale}x: {labels:?}"
                );
            }
            if scale <= 1.0 {
                assert!(
                    labels.iter().any(|text| text == "打印内容"),
                    "print-content options must be visible"
                );
            }
            assert!(
                images.iter().any(|rect| rect.height() >= 200.0),
                "preview collapsed at {scale}x: {images:?}"
            );
            frame.drop_without_applying_deltas();
        }
    }
    #[test]
    #[ignore = "requires Microsoft Edge and Microsoft Print to PDF"]
    fn flow_print_with_notes_reflows_at_full_size_and_separates_note_lines() {
        let markdown = (0..100)
            .map(|index| format!("Paragraph{index:03} has enough words to wrap when the notes column reduces the body width. It should fill the page vertically.\n\n"))
            .collect::<String>();
        let document = crate::flow::parse_markdown_document(&markdown, None);
        let annotations = ["Alpha note content", "Beta note content"]
            .into_iter()
            .map(|text| Annotation {
                kind: "note".into(),
                text: text.into(),
                parts: vec![crate::storage::Anchor {
                    quote: "Paragraph000".into(),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .collect();
        let prepared = prepare(Input::Flow(Arc::new(document), false), "Notes".into(), annotations, 18.0).unwrap();
        let directory = prepared.dir.path().join("reflow-notes");
        let printed = directory.join("printed.pdf");
        let settings = PrintSettings {
            notes: true,
            printer: "Microsoft Print to PDF".into(),
            range: "1".into(),
            output: printed.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let preview = create_vector_preview(prepared.clone(), settings.clone(), directory.clone()).unwrap();
        assert!(preview.pages.len() > 1);
        let layout: Vec<serde_json::Value> = crate::storage::read_json(&directory.join("layout.json")).unwrap();
        assert_eq!(layout[0]["notes"], 2, "{}", layout[0]);
        let source = crate::pdf::PdfDoc::open(&directory.join("vector-source.pdf")).unwrap();
        let source_runs = source.page_text_runs(0);
        let source_first = source_runs.iter().find(|line| line.text.contains("000 has enough"))
            .unwrap_or_else(|| panic!("source text: {:?}", source_runs.iter().take(5).collect::<Vec<_>>()));
        let [paper_width, paper_height] = source.page_sizes()[0];
        let flow = FlowNoteLayout::for_settings(&settings);
        let note_left = paper_width - (flow.margin + flow.column) as f32 * 72.0 / 150.0;
        let body_right = note_left - flow.gap as f32 * 72.0 / 150.0;
        assert!(source_runs.iter().any(|line| line.rect_pt[1] > paper_height * 0.8));
        assert!(source_runs.iter().all(|line| line.rect_pt[0] + line.rect_pt[2] < body_right + 1.0));

        let settings_file = directory.join("driver-settings.json");
        crate::storage::write_json(&settings_file, &settings).unwrap();
        let _printer = VIRTUAL_PRINTER.lock().unwrap();
        run_engine(&prepared, "print-pdf", &settings_file, &directory).unwrap();
        wait_for_pdf_pages(&printed, 1);
        let pdf = crate::pdf::PdfDoc::open(&printed).unwrap();
        let runs = pdf.page_text_runs(0);
        let body_first = runs.iter().find(|line| line.text.contains("000 has enough")).unwrap();
        for (actual, expected) in body_first.rect_pt.into_iter().zip(source_first.rect_pt) {
            assert!((actual - expected).abs() < 1.0);
        }
        let notes: Vec<_> = runs.iter().filter(|line| line.rect_pt[0] > note_left - 1.0).collect();
        let alpha = notes.iter().find(|line| line.text.contains("Alpha"))
            .unwrap_or_else(|| panic!("right-hand notes: {notes:?}; expected x={note_left}; note fragments: {:?}", runs.iter().filter(|line| line.text.contains("Alpha") || line.text.contains("Beta") || line.text.contains("笔记")).collect::<Vec<_>>()));
        let beta = notes.iter().find(|line| line.text.contains("Beta"))
            .unwrap_or_else(|| panic!("right-hand notes: {notes:?}"));
        assert!(alpha.rect_pt[1] + alpha.rect_pt[3] < beta.rect_pt[1]);
        assert!(pdf.render_rgba(0, 1.0).unwrap().image_rects_px.is_empty());
    }

    #[test]
    fn long_notes_continue_without_dropping_text_and_virtual_pdf_prints() {
        let document = crate::flow::parse_markdown_document("目标句子和正文。", None);
        let note = "长笔记内容，需要续页时也必须完整保留。".repeat(100);
        let annotations = vec![Annotation {
            kind: "note".into(),
            text: note.clone(),
            color: "yellow".into(),
            parts: vec![crate::storage::Anchor {
                quote: "目标句子".into(),
                ..Default::default()
            }],
            ..Default::default()
        }];
        let prepared = prepare(
            Input::Flow(Arc::new(document), false),
            "长笔记测试".into(),
            annotations,
            19.0,
        )
        .unwrap();
        let mut settings = PrintSettings {
            notes: true,
            duplex: 1,
            first_note_left: true,
            ..Default::default()
        };
        let output = prepared.dir.path().join("long-note");
        fs::create_dir(&output).unwrap();
        let settings_path = output.join("settings.json");
        crate::storage::write_json(&settings_path, &settings).unwrap();
        let _preview =
            create_preview(Arc::clone(&prepared), settings.clone(), output.clone()).unwrap();
        let layout: Vec<serde_json::Value> =
            crate::storage::read_json(&output.join("layout.json")).unwrap();
        assert!(
            layout.len() > 1,
            "a long note must continue on additional sheets"
        );
        let mut printed_characters = 0;
        for (index, sheet) in layout.iter().enumerate() {
            assert_eq!(sheet["note_left"], index % 2 == 0);
            printed_characters += sheet["note_characters"].as_u64().unwrap();
        }
        assert_eq!(printed_characters, note.chars().count() as u64);
        if prepared
            .printers
            .iter()
            .any(|printer| printer == "Microsoft Print to PDF")
        {
            let _printer = VIRTUAL_PRINTER.lock().unwrap();
            settings.printer = "Microsoft Print to PDF".into();
            settings.duplex = 0;
            let pdf = output.join("virtual-printer-output.pdf");
            settings.output = pdf.to_string_lossy().into_owned();
            settings.range = "1".into();
            crate::storage::write_json(&settings_path, &settings).unwrap();
            let _preview =
                create_preview(Arc::clone(&prepared), settings.clone(), output.clone()).unwrap();
            run_engine(&prepared, "print", &settings_path, &output).unwrap();
            wait_for_pdf_pages(&pdf, 1);
            let bytes = fs::read(&pdf).unwrap();
            assert!(bytes.starts_with(b"%PDF-"));
            assert!(bytes.len() > 1000);
        }
    }
    #[test]
    fn windows_preview_tracks_highlights_notes_and_duplex_sides() {
        let mut document = crate::flow::parse_markdown_document(
            &"目标句子和正文。\n\n第二段正文。\n\n".repeat(40),
            None,
        );
        document.chapters.push(document.chapters[0].clone());
        let annotations = (0..2)
            .map(|index| Annotation {
                kind: "note".into(),
                color: "yellow".into(),
                text: "这是一条打印到边栏的笔记。".into(),
                parts: vec![crate::storage::Anchor {
                    index,
                    quote: "目标句子".into(),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .collect();
        let prepared = prepare(
            Input::Flow(Arc::new(document), false),
            "打印验证".into(),
            annotations,
            19.0,
        )
        .unwrap();
        let mut settings = PrintSettings {
            highlights: false,
            ..Default::default()
        };
        let mut images = Vec::new();
        for step in 0..4 {
            if step == 1 {
                settings.highlights = true;
            }
            if step == 2 {
                settings.notes = true;
                settings.duplex = 1;
            }
            if step == 3 {
                settings.first_note_left = true;
            }
            let output = prepared.dir.path().join(format!("test-{step}"));
            fs::create_dir(&output).unwrap();
            let path = output.join("settings.json");
            crate::storage::write_json(&path, &settings).unwrap();
            let _preview =
                create_preview(Arc::clone(&prepared), settings.clone(), output.clone()).unwrap();
            let pages: Vec<String> = crate::storage::read_json(&output.join("pages.json")).unwrap();
            assert!(pages.len() >= 2);
            images.push(fs::read(output.join(&pages[0])).unwrap());
            if step >= 2 {
                let layout: serde_json::Value =
                    crate::storage::read_json(&output.join("layout.json")).unwrap();
                assert_eq!(layout[0]["note_left"], step == 3);
                assert_eq!(layout[1]["note_left"], step != 3);
                assert_eq!(layout[0]["notes"], 1);
            }
        }
        assert_ne!(
            images[0], images[1],
            "highlight checkbox must change the actual preview"
        );
        assert_ne!(
            images[1], images[2],
            "notes checkbox must add the margin and scale the content"
        );
        assert_ne!(
            images[2], images[3],
            "first-page side must change the page layout"
        );
    }
    #[test]
    fn page_ranges_validate_and_keep_output_order() {
        assert_eq!(selected_pages("1-3,5,3", 5).unwrap(), vec![0, 1, 2, 4]);
        assert_eq!(selected_pages("", 2).unwrap(), vec![0, 1]);
        for range in ["0", "6", "3-1", "a", "1-2-3"] {
            assert!(selected_pages(range, 5).is_err());
        }
    }
    #[test]
    fn unicode_annotation_offsets_are_converted_for_windows_text_layout() {
        let annotation = Annotation {
            kind: "note".into(),
            text: "说明".into(),
            parts: vec![crate::storage::Anchor {
                start: 2,
                quote: "正文".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let marks = marks_for("😀前正文", 0, &[annotation], false);
        assert_eq!(marks[0].start, 3);
        assert_eq!(marks[0].end, 5);
    }
}

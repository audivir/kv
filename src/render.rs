use anyhow::{Context, Result};
use image::imageops::FilterType;
use image::{DynamicImage, GenericImage, GenericImageView, ImageReader, Rgba, RgbaImage};
use libheif_rs::integration::image::register_all_decoding_hooks;
use std::io::{Cursor, Write};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};

use crate::{CacheMode, Plugin, ResizeMode, calculate_dimensions, kv_project_dirs};

use pdfium_render::prelude::{PdfRenderConfig, Pdfium};

use crate::{InputType, KvContext};
use base64::{Engine as _, engine::general_purpose};
use std::path::{Path, PathBuf};

use headless_chrome::protocol::cdp::Page::CaptureScreenshotFormatOption;
use headless_chrome::{Browser, LaunchOptions};

use sha2::{Digest, Sha256};

pub fn add_background(img: &DynamicImage, color: &Rgba<u8>) -> DynamicImage {
    let mut bg = RgbaImage::from_pixel(img.width(), img.height(), *color);
    let rgba = img.to_rgba8();

    for (dst, src) in bg.pixels_mut().zip(rgba.pixels()) {
        let alpha = src[3] as u32;
        if alpha == 255 {
            *dst = *src;
        } else if alpha > 0 {
            // manual blending: src * alpha + bg * (1 - alpha)
            let inv_alpha = 255 - alpha;
            let bg_r = dst[0] as u32;
            let bg_g = dst[1] as u32;
            let bg_b = dst[2] as u32;

            let r = (src[0] as u32 * alpha + bg_r * inv_alpha) / 255;
            let g = (src[1] as u32 * alpha + bg_g * inv_alpha) / 255;
            let b = (src[2] as u32 * alpha + bg_b * inv_alpha) / 255;

            *dst = Rgba([r as u8, g as u8, b as u8, 255]);
        }
    }

    DynamicImage::ImageRgba8(bg)
}

fn postprocess_image(ctx: &KvContext, mut img: DynamicImage) -> DynamicImage {
    let (w, h) = calculate_dimensions(img.dimensions(), ctx.resize_mode, ctx.term_size);

    if w != 0 && h != 0 && (w != img.width() || h != img.height()) {
        img = img.resize_exact(w, h, FilterType::Triangle);
    }

    if let Some(color) = ctx.background_color {
        img = add_background(&img, &color);
    }
    img
}

pub fn render_image(ctx: &KvContext, data: &[u8]) -> Result<DynamicImage> {
    register_all_decoding_hooks();
    let img = ImageReader::new(Cursor::new(&data))
        .with_guessed_format()
        .context("Failed to guess image format")?
        .decode()
        .context("Failed to decode image data")?;
    Ok(postprocess_image(ctx, img))
}

fn has_face(db: &usvg::fontdb::Database, name: &str) -> bool {
    db.faces().any(|face| {
        face.families
            .iter()
            .any(|(n, _)| n.eq_ignore_ascii_case(name))
    })
}

// the built-in monospace default of fontdb ("Courier New") rarely exists outside Windows.
// Try a short per-platform candidate list and keep whichever face is actually installed.
fn resolve_monospace_family(db: &usvg::fontdb::Database) -> String {
    let candidates: &[&str] = if cfg!(target_os = "macos") {
        &["Menlo", "Monaco"]
    } else if cfg!(target_os = "windows") {
        &["Consolas", "Lucida Console"]
    } else {
        &["DejaVu Sans Mono", "Liberation Mono"]
    };

    match candidates.iter().find(|candidate| has_face(db, candidate)) {
        Some(candidate) => candidate.to_string(),
        None => db.family_name(&usvg::fontdb::Family::Monospace).to_string(),
    }
}

// SVGs often name a font literally (`font-family="Arial"`) instead of a generic keyword.
// Alias each missing name to a metric-compatible open font already on the system.
const NAMED_FONT_FALLBACKS: &[(&str, &[&str])] = &[
    ("Arial", &["Liberation Sans", "Arimo", "DejaVu Sans"]),
    ("Helvetica", &["Liberation Sans", "Arimo", "DejaVu Sans"]),
    (
        "Times New Roman",
        &["Liberation Serif", "Tinos", "DejaVu Serif"],
    ),
    (
        "Courier New",
        &["Liberation Mono", "Cousine", "DejaVu Sans Mono"],
    ),
];

fn alias_missing_named_fonts(db: &mut usvg::fontdb::Database) {
    for (missing, candidates) in NAMED_FONT_FALLBACKS {
        if has_face(db, missing) {
            continue;
        }

        let Some(substitute) = candidates.iter().find(|candidate| has_face(db, candidate)) else {
            continue;
        };

        let aliased: Vec<_> = db
            .faces()
            .filter(|face| {
                face.families
                    .iter()
                    .any(|(name, _)| name.eq_ignore_ascii_case(substitute))
            })
            .cloned()
            .collect();

        log::warn!("'{missing}' is not installed. Substituting '{substitute}' instead.");
        for mut face in aliased {
            face.id = usvg::fontdb::ID::dummy();
            face.families.insert(
                0,
                (
                    (*missing).to_string(),
                    usvg::fontdb::Language::English_UnitedStates,
                ),
            );
            db.push_face_info(face);
        }
    }
}

pub fn render_svg(ctx: &KvContext, data: &[u8]) -> Result<DynamicImage> {
    let mut fontdb = usvg::fontdb::Database::new();
    fontdb.load_system_fonts();
    alias_missing_named_fonts(&mut fontdb);
    let monospace_family = resolve_monospace_family(&fontdb);
    fontdb.set_monospace_family(monospace_family);

    let opt = usvg::Options {
        fontdb: std::sync::Arc::new(fontdb),
        ..Default::default()
    };

    let tree = usvg::Tree::from_data(data, &opt).context("Failed to parse SVG")?;
    let size = tree.size().to_int_size();

    let (new_w, new_h) = calculate_dimensions(
        (size.width(), size.height()),
        ctx.resize_mode,
        ctx.term_size,
    );

    let mut pixmap = tiny_skia::Pixmap::new(new_w, new_h)
        .ok_or_else(|| anyhow::anyhow!("Failed to create pixmap"))?;

    if let Some(color) = ctx.background_color {
        pixmap.fill(tiny_skia::Color::from_rgba8(
            color[0], color[1], color[2], color[3],
        ));
    }

    let scale_x = new_w as f32 / size.width() as f32;
    let scale_y = new_h as f32 / size.height() as f32;
    let transform = tiny_skia::Transform::from_scale(scale_x, scale_y);

    resvg::render(&tree, transform, &mut pixmap.as_mut());

    let buffer = RgbaImage::from_raw(new_w, new_h, pixmap.data().to_vec())
        .ok_or_else(|| anyhow::anyhow!("Failed buffer conversion"))?;

    Ok(DynamicImage::ImageRgba8(buffer))
}

static PDFIUM: OnceLock<Pdfium> = OnceLock::new();
// Pdfium's FFI is not safe to call from multiple threads concurrently, even across
// unrelated documents, and its library bindings are process-global (a second bind
// attempt fails with `PdfiumLibraryBindingsAlreadyInitialized`). This lock serializes
// every use of `get_pdfium()`'s result, not just the one-time bind.
static PDFIUM_LOCK: Mutex<()> = Mutex::new(());

/// Name of the `pdfium-binaries` release asset for the current OS/architecture.
fn pdfium_asset_name() -> Result<&'static str> {
    Ok(match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "pdfium-mac-arm64",
        ("macos", "x86_64") => "pdfium-mac-x64",
        ("linux", "aarch64") if cfg!(target_env = "musl") => "pdfium-linux-musl-arm64",
        ("linux", "x86_64") if cfg!(target_env = "musl") => "pdfium-linux-musl-x64",
        ("linux", "aarch64") => "pdfium-linux-arm64",
        ("linux", "x86_64") => "pdfium-linux-x64",
        ("windows", "aarch64") => "pdfium-win-arm64",
        ("windows", "x86_64") => "pdfium-win-x64",
        (os, arch) => anyhow::bail!("No prebuilt pdfium library available for {os}/{arch}"),
    })
}

/// Downloads a prebuilt `libpdfium` from `pdfium-binaries` into `data_dir`, for platforms where
/// no local or system library is found. Mirrors how `headless_chrome` self-installs Chrome.
///
/// Extracts to a process-unique temporary path and renames it into `data_dir`, making the
/// install atomic with respect to concurrent `kv` processes on the same machine.
fn download_pdfium(data_dir: &Path) -> Result<()> {
    let asset = pdfium_asset_name()?;
    let url = format!(
        "https://github.com/bblanchon/pdfium-binaries/releases/latest/download/{asset}.tgz"
    );
    let mut response = ureq::get(&url)
        .call()
        .context("Failed to download pdfium")?;
    let bytes = response
        .body_mut()
        .read_to_vec()
        .context("Failed to read pdfium download")?;

    std::fs::create_dir_all(data_dir).context("Failed to create data directory")?;
    let target_name = Pdfium::pdfium_platform_library_name();
    let target_path = data_dir.join(&target_name);
    let tmp_path = data_dir.join(format!(
        "{}.{}.tmp",
        target_name.to_string_lossy(),
        std::process::id()
    ));
    let decoder = flate2::read::GzDecoder::new(Cursor::new(bytes));
    let mut archive = tar::Archive::new(decoder);
    for entry in archive.entries().context("Failed to read pdfium archive")? {
        let mut entry = entry.context("Failed to read pdfium archive entry")?;
        let path = entry
            .path()
            .context("Failed to read pdfium archive entry path")?;
        if path.file_name() == Some(target_name.as_os_str()) {
            entry
                .unpack(&tmp_path)
                .context("Failed to extract pdfium library")?;
            // On Windows, renaming onto a destination another process currently has open
            // (e.g. already loaded) fails; a pre-existing target_path is a successful install.
            if let Err(err) = std::fs::rename(&tmp_path, &target_path) {
                let _ = std::fs::remove_file(&tmp_path);
                if !target_path.is_file() {
                    return Err(err).context("Failed to install pdfium library");
                }
            }
            return Ok(());
        }
    }
    anyhow::bail!(
        "Downloaded pdfium archive did not contain {}",
        target_name.to_string_lossy()
    )
}

fn get_pdfium() -> Result<&'static Pdfium> {
    if let Some(pdfium) = PDFIUM.get() {
        return Ok(pdfium);
    }

    let data_dir = kv_project_dirs().data_dir;

    let found = Pdfium::bind_to_library(Pdfium::pdfium_platform_library_name_at_path("./"))
        .or_else(|_| {
            Pdfium::bind_to_library(Pdfium::pdfium_platform_library_name_at_path("./pdfium/"))
        })
        // a self-contained install (e.g. no admin rights for a system library directory) can
        // place libpdfium in kv's own XDG data directory instead, next to the Office document
        // cache.
        .or_else(|_| {
            Pdfium::bind_to_library(Pdfium::pdfium_platform_library_name_at_path(&data_dir))
        })
        .or_else(|_| {
            Pdfium::bind_to_library(Pdfium::pdfium_platform_library_name_at_path(
                "/opt/homebrew/lib",
            ))
        })
        .or_else(|_| {
            Pdfium::bind_to_library(Pdfium::pdfium_platform_library_name_at_path(
                "/usr/local/lib",
            ))
        })
        .or_else(|_| Pdfium::bind_to_system_library());

    let bindings = match found {
        Ok(bindings) => bindings,
        Err(_) => {
            eprintln!("libpdfium not found; downloading a prebuilt copy...");
            download_pdfium(&data_dir)?;
            Pdfium::bind_to_library(Pdfium::pdfium_platform_library_name_at_path(&data_dir))?
        }
    };

    Ok(PDFIUM.get_or_init(|| Pdfium::new(bindings)))
}

pub fn render_pdf(ctx: &KvContext, data: &[u8]) -> Result<DynamicImage> {
    let width = match ctx.resize_mode {
        ResizeMode::Manual { width: Some(w), .. } => w,
        ResizeMode::FitWidth | ResizeMode::FitTerminal => ctx.term_size.0,
        _ => {
            if ctx.term_size.0 > 0 {
                ctx.term_size.0
            } else {
                800
            }
        }
    };

    let _guard = PDFIUM_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let pdfium = get_pdfium()?;

    let config = PdfRenderConfig::new()
        .set_target_width(width.try_into().unwrap_or(800))
        .render_form_data(true);

    let document = pdfium.load_pdf_from_byte_slice(data, None)?;
    let pages = document.pages();
    let n_pages = pages.len();

    let selected_indices = if let Some(page_indices) = &ctx.page_indices {
        if page_indices.iter().any(|&i| i32::from(i) >= n_pages) {
            anyhow::bail!("Page index out of range (must be <= {})", n_pages);
        }
        page_indices.clone()
    } else {
        (0..n_pages).map(|i| i as u16).collect()
    };

    let mut images: Vec<RgbaImage> = Vec::with_capacity(selected_indices.len());
    for page_index in selected_indices {
        let page = pages
            .get(page_index.into())
            .context(format!("Failed to get page {}", page_index))?;
        let bitmap = page.render_with_config(&config)?;
        images.push(bitmap.as_image()?.to_rgba8());
    }

    if images.is_empty() {
        anyhow::bail!("No pages found in PDF");
    }

    let max_width = images.iter().map(|img| img.width()).max().unwrap_or(0);
    let total_height = images.iter().map(|img| img.height()).sum::<u32>();

    let mut combined = RgbaImage::new(max_width, total_height);
    let mut current_y = 0;
    for img in images {
        combined.copy_from(&img, 0, current_y)?;
        current_y += img.height();
    }
    Ok(postprocess_image(ctx, DynamicImage::ImageRgba8(combined)))
}

pub fn is_url(s: &[u8]) -> bool {
    s.starts_with(b"http://") || s.starts_with(b"https://") || s.starts_with(b"file://")
}

fn is_url_str(s: &str) -> bool {
    s.starts_with("http://") || s.starts_with("https://") || s.starts_with("file://")
}

pub fn is_html(ctx: &KvContext, extension: &str, s: &[u8]) -> bool {
    ctx.input_type == InputType::Html || extension == "html" || extension == "htm" || is_url(s)
}

const HEADLESS_SHELL_VERSIONS_URL: &str = "https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions-with-downloads.json";

#[derive(serde::Deserialize)]
struct KnownGoodVersions {
    channels: std::collections::HashMap<String, ChromeChannel>,
}

#[derive(serde::Deserialize)]
struct ChromeChannel {
    downloads: std::collections::HashMap<String, Vec<ChromeDownload>>,
}

#[derive(serde::Deserialize)]
struct ChromeDownload {
    platform: String,
    url: String,
}

fn headless_shell_platform() -> Result<&'static str> {
    Ok(match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "linux64",
        ("linux", "aarch64") => "linux-arm64",
        ("macos", "aarch64") => "mac-arm64",
        ("macos", "x86_64") => "mac-x64",
        ("windows", "x86_64") => "win64",
        ("windows", "x86") => "win32",
        (os, arch) => anyhow::bail!("No prebuilt chrome-headless-shell available for {os}/{arch}"),
    })
}

fn headless_shell_executable(data_dir: &Path, platform: &str) -> PathBuf {
    let exe_name = if cfg!(windows) {
        "chrome-headless-shell.exe"
    } else {
        "chrome-headless-shell"
    };
    data_dir
        .join("chrome-headless-shell")
        .join(format!("chrome-headless-shell-{platform}"))
        .join(exe_name)
}

fn download_headless_shell(data_dir: &Path, platform: &str) -> Result<()> {
    let versions: KnownGoodVersions = serde_json::from_str(
        &ureq::get(HEADLESS_SHELL_VERSIONS_URL)
            .call()
            .context("Failed to fetch Chrome for Testing versions")?
            .body_mut()
            .read_to_string()
            .context("Failed to read Chrome for Testing versions")?,
    )
    .context("Failed to parse Chrome for Testing versions")?;
    let url = versions
        .channels
        .get("Stable")
        .and_then(|channel| channel.downloads.get("chrome-headless-shell"))
        .and_then(|downloads| downloads.iter().find(|d| d.platform == platform))
        .map(|download| download.url.clone())
        .ok_or_else(|| anyhow::anyhow!("No chrome-headless-shell download for {platform}"))?;

    std::fs::create_dir_all(data_dir).context("Failed to create data directory")?;
    let mut archive_file =
        tempfile::tempfile_in(data_dir).context("Failed to create temporary file")?;
    let mut response = ureq::get(&url)
        .call()
        .context("Failed to download chrome-headless-shell")?;
    std::io::copy(
        &mut response.body_mut().with_config().limit(u64::MAX).reader(),
        &mut archive_file,
    )
    .context("Failed to download chrome-headless-shell")?;

    let staging = tempfile::tempdir_in(data_dir).context("Failed to create temporary directory")?;
    let mut archive = zip::ZipArchive::new(archive_file)
        .context("Failed to read chrome-headless-shell archive")?;
    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .context("Failed to read chrome-headless-shell archive entry")?;
        let Some(relative_path) = entry.enclosed_name() else {
            continue;
        };
        if relative_path
            .components()
            .any(|c| c.as_os_str() == "locales")
        {
            continue;
        }
        let out_path = staging.path().join(&relative_path);
        if entry.is_dir() {
            std::fs::create_dir_all(&out_path)?;
            continue;
        }
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut out_file = std::fs::File::create(&out_path)
            .with_context(|| format!("Failed to create {}", out_path.display()))?;
        std::io::copy(&mut entry, &mut out_file)
            .context("Failed to extract chrome-headless-shell")?;
        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode() {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&out_path, std::fs::Permissions::from_mode(mode))?;
        }
    }

    let install_dir = data_dir.join("chrome-headless-shell");
    if let Err(err) = std::fs::rename(staging.path(), &install_dir)
        && !headless_shell_executable(data_dir, platform).is_file()
    {
        return Err(err).context("Failed to install chrome-headless-shell");
    }
    Ok(())
}

fn chrome_executable() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("CHROME").map(PathBuf::from)
        && path.is_file()
    {
        return Ok(path);
    }
    if cfg!(target_env = "musl") {
        return headless_chrome::browser::default_executable().map_err(|_| {
            anyhow::anyhow!(
                "No Chromium found. There is no prebuilt headless Chrome for musl; install Chromium \
                 (e.g. `apk add chromium`) or set CHROME to a Chromium executable"
            )
        });
    }
    let platform = headless_shell_platform()?;
    let data_dir = kv_project_dirs().data_dir;
    let executable = headless_shell_executable(&data_dir, platform);
    if !executable.is_file() {
        eprintln!("Downloading chrome-headless-shell...");
        download_headless_shell(&data_dir, platform)?;
    }
    Ok(executable)
}

fn check_chrome_starts(executable: &Path) -> Result<()> {
    if cfg!(windows) {
        return Ok(());
    }
    let output = Command::new(executable)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("Failed to start {}", executable.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let reason = match stderr.trim() {
            "" => output.status.to_string(),
            stderr => stderr.to_owned(),
        };
        anyhow::bail!("{} cannot start: {reason}", executable.display());
    }
    Ok(())
}

pub fn find_chrome() -> Result<PathBuf> {
    let executable = chrome_executable()?;
    check_chrome_starts(&executable)?;
    Ok(executable)
}

pub fn render_html_chrome(ctx: &KvContext, data: &[u8]) -> Result<DynamicImage> {
    render_html_chrome_with(ctx, data, find_chrome()?)
}

pub fn render_html_chrome_with(
    ctx: &KvContext,
    data: &[u8],
    executable: PathBuf,
) -> Result<DynamicImage> {
    let data_str = std::str::from_utf8(data)?;
    let url: String = if is_url_str(data_str) {
        data_str.to_owned()
    } else {
        let path = PathBuf::from(data_str);
        if path.exists() {
            let absolute_path = path.canonicalize()?;
            format!("file://{}", absolute_path.display())
        } else {
            format!(
                "data:text/html;base64,{}",
                general_purpose::STANDARD.encode(data)
            )
        }
    };

    let user_data_dir = kv_project_dirs().data_dir.join("chromium");
    std::fs::create_dir_all(&user_data_dir)?;
    let browser = Browser::new(LaunchOptions {
        headless: true,
        path: Some(executable),
        user_data_dir: Some(user_data_dir),
        // Chrome's sandbox setup can hang indefinitely in restricted environments
        // (containers, some CI runners); disabling it is standard practice for
        // headless automation. avoids Chrome crashing when /dev/shm is small too.
        sandbox: false,
        args: vec![std::ffi::OsStr::new("--disable-dev-shm-usage")],
        ..Default::default()
    })?;
    let tab = browser.new_tab()?;
    tab.navigate_to(&url)?;
    tab.wait_for_element("body")?;
    let png_data = tab.capture_screenshot(CaptureScreenshotFormatOption::Png, None, None, true)?;
    render_image(ctx, &png_data)
}

/// Converts DOCX bytes to PDF using bundled fonts.
fn docx_to_pdf(data: &[u8]) -> Result<Vec<u8>> {
    let mut fonts = f_office::FontDatabase::new();
    f_office_fonts::open_fonts::add_missing(&mut fonts).context("Failed to load Office fonts")?;
    let document = f_office::Document::open(data, &fonts, &f_office::Options::default())
        .context("Failed to open DOCX")?;
    let pdf = document
        .value
        .write_pdf()
        .context("Failed to convert DOCX to PDF")?
        .value;
    Ok(pdf)
}

/// Converts spreadsheets, presentations, and legacy documents to PDF when LibreOffice is available.
fn libreoffice_pdf(data: &[u8], extension: &str) -> Result<Option<Vec<u8>>> {
    let dir = tempfile::tempdir()?;
    let source = dir.path().join(format!("input.{extension}"));
    std::fs::write(&source, data)?;
    let result = Command::new("soffice")
        .args(["--headless", "--convert-to", "pdf", "--outdir"])
        .arg(dir.path())
        .arg(source)
        .output();
    let output = match result {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        result => result.context("Failed to start LibreOffice")?,
    };
    if !output.status.success() {
        anyhow::bail!(
            "LibreOffice conversion failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let pdf = std::fs::read(dir.path().join("input.pdf"))
        .context("LibreOffice did not produce a readable PDF")?;
    Ok(Some(pdf))
}

/// Renders Office previews or returns `None` when LibreOffice is needed but unavailable.
pub fn render_office(
    ctx: &KvContext,
    data: &[u8],
    extension: &str,
) -> Result<Option<DynamicImage>> {
    let use_libreoffice = matches!(extension, "doc" | "xls" | "xlsx" | "ppt" | "pptx");

    let cache_dir = match &ctx.cache_mode {
        CacheMode::Disabled => None,
        CacheMode::Default => Some(kv_project_dirs().cache_dir),
        CacheMode::Custom(path) => Some(path.clone()),
    };
    let cache_path = cache_dir.as_ref().map(|dir| {
        let hash = hex::encode(Sha256::digest(data));
        let prefix = if use_libreoffice { "" } else { "f-office-" };
        dir.join(format!("{prefix}{hash}.pdf"))
    });
    if let Some(path) = &cache_path
        && path.try_exists()?
    {
        return render_pdf(ctx, &std::fs::read(path)?).map(Some);
    }

    let pdf = if use_libreoffice {
        let Some(pdf) = libreoffice_pdf(data, extension)? else {
            return Ok(None);
        };
        pdf
    } else {
        docx_to_pdf(data)?
    };

    if let (Some(dir), Some(path)) = (cache_dir, cache_path) {
        std::fs::create_dir_all(&dir).context("Failed to create cache directory")?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(&pdf)?;
        file.persist(path)
            .context("Failed to cache Office preview")?;
    }
    render_pdf(ctx, &pdf).map(Some)
}

pub fn render_plugin(ctx: &KvContext, data: &[u8], plugin: &Plugin) -> Result<DynamicImage> {
    let temp_dir_guard = tempfile::tempdir()?;
    let mut command_parts =
        shell_words::split(&plugin.path).context("Invalid command string in plugin config")?;

    if command_parts.is_empty() {
        anyhow::bail!("Plugin command is empty");
    }

    let program = command_parts.remove(0);
    let mut cmd = Command::new(program);

    if let (Some(i), Some(o)) = (&plugin.placeholder, &plugin.output_placeholder)
        && i == o
    {
        anyhow::bail!("Input placeholder equals output placeholder");
    }

    let mut input_path_opts = None;
    if let Some(placeholder) = &plugin.placeholder {
        let path = temp_dir_guard.path().join("input_tmp");
        std::fs::write(&path, data)?;
        input_path_opts = Some((placeholder.clone(), path.to_string_lossy().to_string()));
    }

    let mut output_path_opts = None;
    if let Some(output_placeholder) = &plugin.output_placeholder {
        let path = temp_dir_guard.path().join("output_tmp");
        output_path_opts = Some((
            output_placeholder.clone(),
            path.to_string_lossy().to_string(),
        ));
    }

    let mut replaced_input = false;
    let mut replaced_output = false;
    let mut replacements = Vec::new();
    if let Some((p, path)) = &input_path_opts {
        replacements.push((p, path, &mut replaced_input));
    }
    if let Some((p, path)) = &output_path_opts {
        replacements.push((p, path, &mut replaced_output));
    }

    // This ensures "{{}}" is checked before "{}" automatically
    replacements.sort_by_key(|(p, _, _)| std::cmp::Reverse(p.len()));

    for arg in command_parts {
        let mut final_arg = arg;
        for (placeholder, path, flag) in replacements.iter_mut() {
            if final_arg.contains(*placeholder) {
                final_arg = final_arg.replace(*placeholder, path);
                **flag = true;
            }
        }
        cmd.arg(final_arg);
    }

    if input_path_opts.is_some() && !replaced_input {
        anyhow::bail!("Input placeholder not found in arguments");
    }
    if output_path_opts.is_some() && !replaced_output {
        anyhow::bail!("Output placeholder not found in arguments");
    }

    // pipe outputs correctly
    if input_path_opts.is_none() {
        cmd.stdin(Stdio::piped());
    }
    if output_path_opts.is_none() {
        cmd.stdout(Stdio::piped());
    }
    cmd.stderr(Stdio::inherit());

    let mut child = cmd.spawn().context("Failed to spawn plugin command")?;

    if input_path_opts.is_none() {
        let mut stdin = child.stdin.take().context("Failed to open stdin")?;
        stdin
            .write_all(data)
            .context("Failed to write to plugin stdin")?;
        drop(stdin); // Close stdin to assure no more data
    }

    let output = child
        .wait_with_output()
        .context("Plugin execution failed")?;

    if !output.status.success() {
        anyhow::bail!("Plugin exited with error code: {:?}", output.status.code());
    }

    let output_data = if let Some((_, path)) = output_path_opts {
        std::fs::read(path).context("Failed to read plugin output file")?
    } else {
        output.stdout
    };

    // if output is empty raise error
    if output_data.is_empty() {
        anyhow::bail!("Plugin returned no output");
    }

    match plugin.output {
        InputType::Svg => render_svg(ctx, &output_data),
        InputType::Pdf => render_pdf(ctx, &output_data),
        InputType::Html => render_html_chrome(ctx, &output_data),
        _ => Ok(render_image(ctx, &output_data).context("Failed to decode plugin output as image")?),
    }
}

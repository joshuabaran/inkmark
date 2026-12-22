//! Native print dialog support through `org.freedesktop.portal.Print`.
//!
//! The `core` submodule models page geometry, portal errors, request paths, and
//! the two-step `PreparePrint` -> render PDF -> `Print` workflow behind the
//! `PrintPortal` trait. The Linux-only `portal` submodule adapts that trait to
//! `zbus` over the session D-Bus.

use std::path::PathBuf;

/// Snapshot of a Markdown tab ready to print off the UI thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrintJob {
    pub tab_id: u64,
    pub title: String,
    pub output_basename: Option<String>,
    pub markdown: String,
    pub base_dir: Option<PathBuf>,
    pub fallback_title: Option<String>,
}

/// Final result of a background print job reported back to the UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrintOutcome {
    Printed,
    Cancelled,
    NoBackend { detail: String },
    Failed(String),
}

/// Prints a document using the platform's native print portal.
pub fn print_document(job: &PrintJob) -> PrintOutcome {
    #[cfg(target_os = "linux")]
    {
        match portal::XdgPrintPortal::connect() {
            Ok(mut portal) => core::run_print_job(&mut portal, job),
            Err(err) => core::portal_error_to_outcome(err),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = job;
        PrintOutcome::NoBackend {
            detail: "Native print dialog requires Linux with xdg-desktop-portal.".to_owned(),
        }
    }
}

#[cfg(any(target_os = "linux", test))]
mod core {
    use inkmark_export::{ExportOptions, PageSpec, PdfOptions};

    use super::{PrintJob, PrintOutcome};

    /// PostScript points per millimeter (`72 / 25.4`).
    pub const MM_TO_PT: f32 = 72.0 / 25.4;

    const DEFAULT_MARGIN_PT: f32 = 54.0;

    /// Page orientation reported by `org.freedesktop.portal.Print`.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum PrintOrientation {
        #[default]
        Portrait,
        Landscape,
        ReversePortrait,
        ReverseLandscape,
    }

    impl PrintOrientation {
        /// Parses a portal or CUPS orientation string (`portrait`, `landscape`,
        /// `reverse-portrait`, `reverse_portrait`, `reverse-landscape`,
        /// `reverse_landscape`), ignoring surrounding whitespace and ASCII case.
        pub fn parse(raw: &str) -> Option<Self> {
            match raw.trim().to_ascii_lowercase().as_str() {
                "portrait" => Some(Self::Portrait),
                "landscape" => Some(Self::Landscape),
                "reverse-portrait" | "reverse_portrait" => Some(Self::ReversePortrait),
                "reverse-landscape" | "reverse_landscape" => Some(Self::ReverseLandscape),
                _ => None,
            }
        }
    }

    /// Raw page-setup values returned by `PreparePrint`, in millimeters before
    /// orientation rotation and margin sanitization.
    #[derive(Clone, Debug, Default, PartialEq)]
    pub struct PortalPageSetup {
        pub width_mm: Option<f64>,
        pub height_mm: Option<f64>,
        pub margin_top_mm: Option<f64>,
        pub margin_right_mm: Option<f64>,
        pub margin_bottom_mm: Option<f64>,
        pub margin_left_mm: Option<f64>,
        pub orientation: Option<PrintOrientation>,
        pub paper_format: Option<String>,
    }

    impl PortalPageSetup {
        /// Converts portal page-setup values into a valid [`PageSpec`] in points.
        ///
        /// Invalid or missing dimensions fall back to `paper_format` and then to
        /// US Letter. Explicit `0.0` mm margins are preserved for borderless
        /// printing, while missing or overlapping margins are replaced so the
        /// returned spec always leaves positive printable area.
        pub fn to_page_spec(&self) -> PageSpec {
            let (phys_w_pt, phys_h_pt) = self.resolve_portrait_size_pt();
            let top = margin_mm_to_pt(self.margin_top_mm);
            let right = margin_mm_to_pt(self.margin_right_mm);
            let bottom = margin_mm_to_pt(self.margin_bottom_mm);
            let left = margin_mm_to_pt(self.margin_left_mm);

            let (
                width_pt,
                height_pt,
                mut margin_top_pt,
                mut margin_right_pt,
                mut margin_bottom_pt,
                mut margin_left_pt,
            ) = match self.orientation.unwrap_or_default() {
                PrintOrientation::Portrait => (phys_w_pt, phys_h_pt, top, right, bottom, left),
                PrintOrientation::ReversePortrait => {
                    (phys_w_pt, phys_h_pt, bottom, left, top, right)
                }
                PrintOrientation::Landscape => (phys_h_pt, phys_w_pt, left, top, right, bottom),
                PrintOrientation::ReverseLandscape => {
                    (phys_h_pt, phys_w_pt, right, bottom, left, top)
                }
            };

            let min_w = (width_pt * 0.5).min(36.0);
            if margin_left_pt + margin_right_pt >= width_pt - min_w {
                let fallback = (width_pt * 0.1).min(DEFAULT_MARGIN_PT);
                margin_left_pt = fallback;
                margin_right_pt = fallback;
            }
            if width_pt - margin_left_pt - margin_right_pt <= 0.0 {
                margin_left_pt = 0.0;
                margin_right_pt = 0.0;
            }

            let min_h = (height_pt * 0.5).min(36.0);
            if margin_top_pt + margin_bottom_pt >= height_pt - min_h {
                let fallback = (height_pt * 0.1).min(DEFAULT_MARGIN_PT);
                margin_top_pt = fallback;
                margin_bottom_pt = fallback;
            }
            if height_pt - margin_top_pt - margin_bottom_pt <= 0.0 {
                margin_top_pt = 0.0;
                margin_bottom_pt = 0.0;
            }

            PageSpec {
                width_pt,
                height_pt,
                margin_top_pt,
                margin_right_pt,
                margin_bottom_pt,
                margin_left_pt,
            }
        }

        fn resolve_portrait_size_pt(&self) -> (f32, f32) {
            if let (Some(w_mm), Some(h_mm)) = (self.width_mm, self.height_mm)
                && let Some(pt) = mm_pair_to_pt(w_mm, h_mm)
            {
                return pt;
            }
            if let Some((w_mm, h_mm)) = self.paper_format.as_deref().and_then(paper_format_mm)
                && let Some(pt) = mm_pair_to_pt(w_mm, h_mm)
            {
                return pt;
            }
            let letter = PageSpec::letter();
            (letter.width_pt, letter.height_pt)
        }
    }

    fn mm_pair_to_pt(w_mm: f64, h_mm: f64) -> Option<(f32, f32)> {
        if !w_mm.is_finite() || !h_mm.is_finite() || w_mm <= 0.0 || h_mm <= 0.0 {
            return None;
        }
        let w_pt = (w_mm as f32) * MM_TO_PT;
        let h_pt = (h_mm as f32) * MM_TO_PT;
        if w_pt.is_finite() && h_pt.is_finite() && w_pt > 0.0 && h_pt > 0.0 {
            Some((w_pt, h_pt))
        } else {
            None
        }
    }

    fn margin_mm_to_pt(mm: Option<f64>) -> f32 {
        match mm {
            Some(v) if v.is_finite() && v >= 0.0 => {
                let pt = (v as f32) * MM_TO_PT;
                if pt.is_finite() {
                    pt
                } else {
                    DEFAULT_MARGIN_PT
                }
            }
            _ => DEFAULT_MARGIN_PT,
        }
    }

    fn paper_format_mm(raw: &str) -> Option<(f64, f64)> {
        let norm = raw.trim().to_ascii_lowercase();
        if norm.is_empty() {
            return None;
        }
        if let Some(dims) = known_paper_name_mm(&norm) {
            return Some(dims);
        }
        if let Some((_, suffix)) = norm.rsplit_once('_')
            && let Some(dims) = parse_pwg_dimension_suffix(suffix)
        {
            return Some(dims);
        }
        if let Some((prefix, _)) = norm.rsplit_once('_')
            && let Some(dims) = known_paper_name_mm(prefix)
        {
            return Some(dims);
        }
        None
    }

    fn known_paper_name_mm(name: &str) -> Option<(f64, f64)> {
        match name {
            "iso_a4" | "a4" => Some((210.0, 297.0)),
            "na_letter" | "letter" => Some((215.9, 279.4)),
            "na_legal" | "legal" => Some((215.9, 355.6)),
            "iso_a5" | "a5" => Some((148.0, 210.0)),
            "iso_a3" | "a3" => Some((297.0, 420.0)),
            "iso_b5" | "b5" => Some((176.0, 250.0)),
            "na_executive" | "executive" => Some((184.15, 266.7)),
            _ => None,
        }
    }

    fn parse_pwg_dimension_suffix(suffix: &str) -> Option<(f64, f64)> {
        let (body, scale) = if let Some(mm) = suffix.strip_suffix("mm") {
            (mm, 1.0)
        } else {
            let inch = suffix.strip_suffix("in")?;
            (inch, 25.4)
        };
        let (w_str, h_str) = body.split_once('x')?;
        let w = w_str.parse::<f64>().ok()?;
        let h = h_str.parse::<f64>().ok()?;
        if w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0 {
            Some((w * scale, h * scale))
        } else {
            None
        }
    }

    /// Output of `PreparePrint`: the resolved page geometry and the portal token to
    /// pass to `Print`.
    #[derive(Clone, Debug, PartialEq)]
    pub struct PreparedPrint {
        pub page: PageSpec,
        pub token: u32,
    }

    /// Error returned by a [`PrintPortal`] implementation.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum PortalError {
        Cancelled,
        NoBackend(String),
        Failed(String),
    }

    /// Stage of the portal interaction, used to decide whether a missing D-Bus
    /// service or interface should trigger the PDF-viewer fallback.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum PortalPhase {
        ConnectOrPrepare,
        Print,
    }

    /// Classifies a D-Bus error name and message into a [`PortalError`].
    ///
    /// Missing portal services, missing `org.freedesktop.portal.Print` interfaces,
    /// and D-Bus spawn errors map to [`PortalError::NoBackend`] during
    /// [`PortalPhase::ConnectOrPrepare`], and to [`PortalError::Failed`] once
    /// printing has already started.
    pub fn classify_dbus_error(
        error_name: Option<&str>,
        message: &str,
        phase: PortalPhase,
    ) -> PortalError {
        let detail = format_dbus_detail(error_name, message);
        if phase == PortalPhase::ConnectOrPrepare && is_no_backend_dbus_error(error_name, message) {
            PortalError::NoBackend(detail)
        } else {
            PortalError::Failed(detail)
        }
    }

    fn is_no_backend_dbus_error(error_name: Option<&str>, message: &str) -> bool {
        let Some(name) = error_name else {
            return false;
        };
        if matches!(
            name,
            "org.freedesktop.DBus.Error.ServiceUnknown"
                | "org.freedesktop.DBus.Error.NameHasNoOwner"
                | "org.freedesktop.DBus.Error.UnknownObject"
                | "org.freedesktop.DBus.Error.UnknownInterface"
                | "org.freedesktop.DBus.Error.UnknownMethod"
                | "org.freedesktop.DBus.Error.UnknownProperty"
                | "org.freedesktop.portal.Error.NotFound"
        ) {
            return true;
        }
        if name.starts_with("org.freedesktop.DBus.Error.Spawn.") {
            return true;
        }
        if name == "org.freedesktop.DBus.Error.InvalidArgs" {
            let lower = message.to_ascii_lowercase();
            if lower.contains("no such interface")
                || lower.contains("no such property")
                || lower.contains("unknown interface")
                || lower.contains("unknown property")
                || ((lower.contains("interface") || lower.contains("property"))
                    && (lower.contains("not found")
                        || lower.contains("does not exist")
                        || lower.contains("doesn't exist")))
            {
                return true;
            }
        }
        false
    }

    fn format_dbus_detail(error_name: Option<&str>, message: &str) -> String {
        let msg = message.trim();
        match (error_name, msg.is_empty()) {
            (Some(name), false) if msg.contains(name) => msg.to_owned(),
            (Some(name), false) => format!("{name}: {msg}"),
            (Some(name), true) => name.to_owned(),
            (None, false) => msg.to_owned(),
            (None, true) => "D-Bus error".to_owned(),
        }
    }

    /// Computes the predicted `org.freedesktop.portal.Request` object path from the
    /// connection's unique bus name and caller-chosen `handle_token`.
    pub fn request_handle_path(
        unique_name: &str,
        handle_token: &str,
    ) -> Result<String, PortalError> {
        let stripped = unique_name.strip_prefix(':').unwrap_or(unique_name);
        let sender = stripped.replace('.', "_");
        if !is_valid_dbus_path_segment(&sender) {
            return Err(PortalError::Failed(format!(
                "Invalid D-Bus unique name for portal request path: {unique_name:?}"
            )));
        }
        if !is_valid_dbus_path_segment(handle_token) {
            return Err(PortalError::Failed(format!(
                "Invalid portal handle token: {handle_token:?}"
            )));
        }
        Ok(format!(
            "/org/freedesktop/portal/desktop/request/{sender}/{handle_token}"
        ))
    }

    fn is_valid_dbus_path_segment(segment: &str) -> bool {
        !segment.is_empty()
            && segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    }

    /// Minimal abstraction over `org.freedesktop.portal.Print` so the print
    /// workflow can be tested without a live D-Bus session.
    pub trait PrintPortal {
        fn prepare_print(
            &mut self,
            title: &str,
            output_basename: Option<&str>,
        ) -> Result<PreparedPrint, PortalError>;

        fn print(&mut self, title: &str, pdf_bytes: &[u8], token: u32) -> Result<(), PortalError>;
    }

    /// Runs the two-step portal print workflow: negotiate page setup via
    /// `PreparePrint`, render the Markdown document to PDF for that [`PageSpec`],
    /// and hand the PDF bytes to `Print`.
    pub fn run_print_job<P: PrintPortal>(portal: &mut P, job: &PrintJob) -> PrintOutcome {
        let prepared = match portal.prepare_print(&job.title, job.output_basename.as_deref()) {
            Ok(prepared) => prepared,
            Err(err) => return portal_error_to_outcome(err),
        };

        let export_opts = ExportOptions {
            base_dir: job.base_dir.as_deref(),
            fallback_title: job.fallback_title.as_deref(),
            ..Default::default()
        };
        let pdf_opts = PdfOptions {
            page: prepared.page,
            ..PdfOptions::default()
        };
        let pdf_bytes = match inkmark_export::export_pdf(&job.markdown, &export_opts, &pdf_opts) {
            Ok(bytes) => bytes,
            Err(err) => return PrintOutcome::Failed(format!("Print failed: {err}")),
        };

        match portal.print(&job.title, &pdf_bytes, prepared.token) {
            Ok(()) => PrintOutcome::Printed,
            Err(err) => portal_error_to_outcome(err),
        }
    }

    pub(super) fn portal_error_to_outcome(err: PortalError) -> PrintOutcome {
        match err {
            PortalError::Cancelled => PrintOutcome::Cancelled,
            PortalError::NoBackend(detail) => PrintOutcome::NoBackend { detail },
            PortalError::Failed(message) => PrintOutcome::Failed(message),
        }
    }
}

#[cfg(target_os = "linux")]
mod portal {
    use std::collections::HashMap;
    use std::fs::{File, OpenOptions};
    use std::io::{Seek, SeekFrom, Write};
    use std::os::fd::{AsFd, AsRawFd, OwnedFd};
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use rustix::fs::{MemfdFlags, SealFlags};
    use zbus::DBusError;
    use zbus::blocking::proxy::Builder as ProxyBuilder;
    use zbus::blocking::{Connection, Proxy};
    use zbus::proxy::CacheProperties;
    use zbus::zvariant::{Dict, Fd, OwnedObjectPath, OwnedValue, Value};

    use super::core::{
        PortalError, PortalPageSetup, PortalPhase, PreparedPrint, PrintOrientation, PrintPortal,
        classify_dbus_error, request_handle_path,
    };

    const PORTAL_DEST: &str = "org.freedesktop.portal.Desktop";
    const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
    const PRINT_IFACE: &str = "org.freedesktop.portal.Print";
    const REQUEST_IFACE: &str = "org.freedesktop.portal.Request";

    static HANDLE_SEQ: AtomicU64 = AtomicU64::new(1);

    pub(super) struct XdgPrintPortal {
        conn: Connection,
        print_proxy: Proxy<'static>,
        version: u32,
    }

    impl XdgPrintPortal {
        pub(super) fn connect() -> Result<Self, PortalError> {
            let conn = Connection::session()
                .map_err(|err| classify_zbus_error(&err, PortalPhase::ConnectOrPrepare))?;
            let print_proxy: Proxy<'static> = ProxyBuilder::new(&conn)
                .destination(PORTAL_DEST)
                .map_err(|err| classify_zbus_error(&err, PortalPhase::ConnectOrPrepare))?
                .path(PORTAL_PATH)
                .map_err(|err| classify_zbus_error(&err, PortalPhase::ConnectOrPrepare))?
                .interface(PRINT_IFACE)
                .map_err(|err| classify_zbus_error(&err, PortalPhase::ConnectOrPrepare))?
                .cache_properties(CacheProperties::No)
                .build()
                .map_err(|err| classify_zbus_error(&err, PortalPhase::ConnectOrPrepare))?;
            let version: u32 = print_proxy
                .get_property("version")
                .map_err(|err| classify_zbus_error(&err, PortalPhase::ConnectOrPrepare))?;
            Ok(Self {
                conn,
                print_proxy,
                version,
            })
        }

        fn build_request_proxy<'p>(
            &self,
            path: &'p str,
            phase: PortalPhase,
        ) -> Result<Proxy<'p>, PortalError> {
            ProxyBuilder::new(&self.conn)
                .destination(PORTAL_DEST)
                .map_err(|err| classify_zbus_error(&err, phase))?
                .path(path)
                .map_err(|err| classify_zbus_error(&err, phase))?
                .interface(REQUEST_IFACE)
                .map_err(|err| classify_zbus_error(&err, phase))?
                .cache_properties(CacheProperties::No)
                .build()
                .map_err(|err| classify_zbus_error(&err, phase))
        }

        fn call_portal_request<F>(
            &self,
            phase: PortalPhase,
            invoke: F,
        ) -> Result<HashMap<String, OwnedValue>, PortalError>
        where
            F: FnOnce(&str) -> zbus::Result<OwnedObjectPath>,
        {
            let token = next_handle_token();
            let unique_name = self.conn.unique_name().ok_or_else(|| {
                PortalError::Failed("D-Bus session connection has no unique name".to_owned())
            })?;
            let predicted_path = request_handle_path(unique_name.as_str(), &token)?;
            let predicted_proxy = self.build_request_proxy(predicted_path.as_str(), phase)?;
            let mut signals = predicted_proxy
                .receive_signal("Response")
                .map_err(|err| classify_zbus_error(&err, phase))?;

            let returned_handle = invoke(&token).map_err(|err| classify_zbus_error(&err, phase))?;

            let returned_proxy;
            let active_proxy = if returned_handle.as_str() != predicted_path {
                returned_proxy = self.build_request_proxy(returned_handle.as_str(), phase)?;
                match returned_proxy.receive_signal("Response") {
                    Ok(stream) => {
                        signals = stream;
                        &returned_proxy
                    }
                    Err(err) => {
                        let _ = close_request(&returned_proxy);
                        return Err(classify_zbus_error(&err, phase));
                    }
                }
            } else {
                &predicted_proxy
            };

            let msg = match signals.next() {
                Some(msg) => msg,
                None => {
                    let _ = close_request(active_proxy);
                    return Err(PortalError::Failed(
                        "Print portal closed without sending a response".to_owned(),
                    ));
                }
            };
            let (code, results): (u32, HashMap<String, OwnedValue>) = match msg.body().deserialize()
            {
                Ok(parsed) => parsed,
                Err(err) => {
                    let _ = close_request(active_proxy);
                    return Err(PortalError::Failed(format!(
                        "Invalid Print portal response: {err}"
                    )));
                }
            };
            match code {
                0 => Ok(results),
                1 => Err(PortalError::Cancelled),
                other => Err(PortalError::Failed(format!(
                    "Print portal returned error code {other}"
                ))),
            }
        }
    }

    impl PrintPortal for XdgPrintPortal {
        fn prepare_print(
            &mut self,
            title: &str,
            output_basename: Option<&str>,
        ) -> Result<PreparedPrint, PortalError> {
            let mut settings: HashMap<&str, Value<'_>> = HashMap::new();
            settings.insert("output-file-format", Value::from("PDF"));
            if let Some(basename) = output_basename.filter(|b| !b.is_empty()) {
                settings.insert("output-basename", Value::from(basename));
            }
            let page_setup: HashMap<&str, Value<'_>> = HashMap::new();

            let results = self.call_portal_request(PortalPhase::ConnectOrPrepare, |token| {
                let mut options: HashMap<&str, Value<'_>> = HashMap::new();
                options.insert("handle_token", Value::from(token));
                options.insert("modal", Value::from(true));
                if self.version >= 3 {
                    options.insert("supported_output_file_formats", Value::from(vec!["pdf"]));
                }
                self.print_proxy
                    .call("PreparePrint", &("", title, settings, page_setup, options))
            })?;

            parse_prepare_print_results(&results)
        }

        fn print(&mut self, title: &str, pdf_bytes: &[u8], token: u32) -> Result<(), PortalError> {
            let fd = pdf_to_readonly_fd(pdf_bytes)?;
            let call_result = self.call_portal_request(PortalPhase::Print, |handle_token| {
                let mut options: HashMap<&str, Value<'_>> = HashMap::new();
                options.insert("handle_token", Value::from(handle_token));
                options.insert("modal", Value::from(true));
                options.insert("token", Value::from(token));
                if self.version >= 3 {
                    options.insert("supported_output_file_formats", Value::from(vec!["pdf"]));
                }
                self.print_proxy
                    .call("Print", &("", title, Fd::from(fd.as_fd()), options))
            });
            drop(fd);
            call_result.map(|_| ())
        }
    }

    fn close_request(proxy: &Proxy<'_>) -> zbus::Result<()> {
        proxy.call("Close", &())
    }

    fn next_handle_token() -> String {
        let pid = std::process::id();
        let seq = HANDLE_SEQ.fetch_add(1, Ordering::Relaxed);
        let salt = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        format!("inkmark_print_{pid}_{seq}_{salt:x}")
    }

    fn classify_zbus_error(err: &zbus::Error, phase: PortalPhase) -> PortalError {
        match err {
            zbus::Error::MethodError(name, desc, _) => {
                classify_dbus_error(Some(name.as_str()), desc.as_deref().unwrap_or(""), phase)
            }
            zbus::Error::FDO(fdo_err) => match &**fdo_err {
                zbus::fdo::Error::ZBus(inner) => classify_zbus_error(inner, phase),
                other => {
                    let name = other.name();
                    let detail = other.description().unwrap_or("");
                    classify_dbus_error(Some(name.as_str()), detail, phase)
                }
            },
            zbus::Error::InterfaceNotFound
            | zbus::Error::Address(_)
            | zbus::Error::Connection(_, _)
            | zbus::Error::InputOutput(_)
            | zbus::Error::Handshake(_) => {
                if phase == PortalPhase::ConnectOrPrepare {
                    PortalError::NoBackend(err.to_string())
                } else {
                    PortalError::Failed(err.to_string())
                }
            }
            other => PortalError::Failed(other.to_string()),
        }
    }

    pub(super) fn parse_prepare_print_results(
        results: &HashMap<String, OwnedValue>,
    ) -> Result<PreparedPrint, PortalError> {
        let token = results.get("token").and_then(value_as_u32).ok_or_else(|| {
            PortalError::Failed(
                "Print portal PreparePrint response missing valid uint32 token".to_owned(),
            )
        })?;
        let mut setup = PortalPageSetup::default();

        if let Some(page_setup) = results.get("page-setup").and_then(value_as_dict) {
            setup.width_mm = dict_get_f64(page_setup, "Width");
            setup.height_mm = dict_get_f64(page_setup, "Height");
            setup.margin_top_mm = dict_get_f64(page_setup, "MarginTop");
            setup.margin_right_mm = dict_get_f64(page_setup, "MarginRight");
            setup.margin_bottom_mm = dict_get_f64(page_setup, "MarginBottom");
            setup.margin_left_mm = dict_get_f64(page_setup, "MarginLeft");
            setup.orientation =
                dict_get_str(page_setup, "Orientation").and_then(PrintOrientation::parse);
            setup.paper_format = dict_get_str(page_setup, "Name")
                .or_else(|| dict_get_str(page_setup, "PPDName"))
                .map(str::to_owned);
        }

        if let Some(settings) = results.get("settings").and_then(value_as_dict) {
            if setup.width_mm.is_none() {
                setup.width_mm = dict_get_f64_or_parsed_str(settings, "paper-width");
            }
            if setup.height_mm.is_none() {
                setup.height_mm = dict_get_f64_or_parsed_str(settings, "paper-height");
            }
            if setup.orientation.is_none() {
                setup.orientation =
                    dict_get_str(settings, "orientation").and_then(PrintOrientation::parse);
            }
            if setup.paper_format.is_none() {
                setup.paper_format = dict_get_str(settings, "paper-format").map(str::to_owned);
            }
        }

        Ok(PreparedPrint {
            page: setup.to_page_spec(),
            token,
        })
    }

    fn unwrap_value<'a>(mut value: &'a Value<'a>) -> &'a Value<'a> {
        while let Value::Value(inner) = value {
            value = inner;
        }
        value
    }

    fn value_as_u32(owned: &OwnedValue) -> Option<u32> {
        let value: &Value<'_> = owned;
        match unwrap_value(value) {
            Value::U32(v) => Some(*v),
            _ => u32::try_from(owned).ok(),
        }
    }

    fn value_as_dict<'a>(owned: &'a OwnedValue) -> Option<&'a Dict<'a, 'a>> {
        let value: &'a Value<'a> = owned;
        match unwrap_value(value) {
            Value::Dict(dict) => Some(dict),
            _ => None,
        }
    }

    fn dict_lookup<'a>(dict: &'a Dict<'a, 'a>, key: &str) -> Option<&'a Value<'a>> {
        for (k, v) in dict.iter() {
            if let Value::Str(s) = unwrap_value(k)
                && s.as_str() == key
            {
                return Some(unwrap_value(v));
            }
        }
        None
    }

    fn dict_get_f64(dict: &Dict<'_, '_>, key: &str) -> Option<f64> {
        match dict_lookup(dict, key)? {
            Value::F64(v) => Some(*v),
            _ => None,
        }
    }

    fn dict_get_str<'a>(dict: &'a Dict<'a, 'a>, key: &str) -> Option<&'a str> {
        match dict_lookup(dict, key)? {
            Value::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn dict_get_f64_or_parsed_str(dict: &Dict<'_, '_>, key: &str) -> Option<f64> {
        match dict_lookup(dict, key)? {
            Value::F64(v) => Some(*v),
            Value::Str(s) => s.trim().parse::<f64>().ok(),
            _ => None,
        }
    }

    pub(super) fn pdf_to_readonly_fd(pdf_bytes: &[u8]) -> Result<OwnedFd, PortalError> {
        if let Ok(fd) = pdf_to_sealed_memfd(pdf_bytes) {
            return Ok(fd);
        }
        pdf_to_unlinked_temp_fd(pdf_bytes)
    }

    fn pdf_to_sealed_memfd(pdf_bytes: &[u8]) -> std::io::Result<OwnedFd> {
        let memfd = rustix::fs::memfd_create(
            c"inkmark-print",
            MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
        )?;
        let mut file = File::from(memfd);
        file.write_all(pdf_bytes)?;
        file.seek(SeekFrom::Start(0))?;
        let seals = SealFlags::WRITE | SealFlags::SHRINK | SealFlags::GROW | SealFlags::SEAL;
        rustix::fs::fcntl_add_seals(&file, seals)?;
        let proc_path = format!("/proc/self/fd/{}", file.as_raw_fd());
        match File::open(proc_path) {
            Ok(readonly) => Ok(OwnedFd::from(readonly)),
            Err(_) => Ok(OwnedFd::from(file)),
        }
    }

    pub(super) fn pdf_to_unlinked_temp_fd(pdf_bytes: &[u8]) -> Result<OwnedFd, PortalError> {
        let dir = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..32 {
            let seq = HANDLE_SEQ.fetch_add(1, Ordering::Relaxed);
            let salt = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.subsec_nanos());
            let path = dir.join(format!("inkmark-print-{pid}-{seq}-{salt:x}.pdf"));
            let open = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path);
            match open {
                Ok(mut writer) => {
                    let result = (|| -> std::io::Result<OwnedFd> {
                        writer.write_all(pdf_bytes)?;
                        writer.flush()?;
                        let proc_path = format!("/proc/self/fd/{}", writer.as_raw_fd());
                        let readonly = File::open(proc_path).or_else(|_| File::open(&path))?;
                        Ok(OwnedFd::from(readonly))
                    })();
                    let _ = std::fs::remove_file(&path);
                    return result.map_err(|err| {
                        PortalError::Failed(format!("Failed to stage PDF for printing: {err}"))
                    });
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    return Err(PortalError::Failed(format!(
                        "Failed to create temporary print file: {err}"
                    )));
                }
            }
        }
        Err(PortalError::Failed(
            "Failed to create unique temporary print file".to_owned(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use inkmark_export::{ExportOptions, PageSpec, PdfOptions};

    use super::core::*;
    use super::*;

    #[test]
    fn orientation_parses_all_variants_case_and_separator_insensitively() {
        assert_eq!(
            PrintOrientation::parse("portrait"),
            Some(PrintOrientation::Portrait)
        );
        assert_eq!(
            PrintOrientation::parse("  LANDSCAPE \n"),
            Some(PrintOrientation::Landscape)
        );
        assert_eq!(
            PrintOrientation::parse("reverse-portrait"),
            Some(PrintOrientation::ReversePortrait)
        );
        assert_eq!(
            PrintOrientation::parse("REVERSE_PORTRAIT"),
            Some(PrintOrientation::ReversePortrait)
        );
        assert_eq!(
            PrintOrientation::parse("reverse-landscape"),
            Some(PrintOrientation::ReverseLandscape)
        );
        assert_eq!(
            PrintOrientation::parse("reverse_landscape"),
            Some(PrintOrientation::ReverseLandscape)
        );
        assert_eq!(PrintOrientation::parse(""), None);
        assert_eq!(PrintOrientation::parse("diagonal"), None);
    }

    #[test]
    fn page_setup_converts_letter_a4_and_custom_sizes() {
        let default_spec = PortalPageSetup::default().to_page_spec();
        assert_eq!(default_spec, PageSpec::letter());

        let a4_setup = PortalPageSetup {
            width_mm: Some(210.0),
            height_mm: Some(297.0),
            ..Default::default()
        };
        let a4 = a4_setup.to_page_spec();
        assert!((a4.width_pt - 210.0 * MM_TO_PT).abs() < 0.01);
        assert!((a4.height_pt - 297.0 * MM_TO_PT).abs() < 0.01);
        assert_eq!(a4.margin_top_pt, 54.0);
        assert_eq!(a4.margin_right_pt, 54.0);
        assert_eq!(a4.margin_bottom_pt, 54.0);
        assert_eq!(a4.margin_left_pt, 54.0);

        let custom = PortalPageSetup {
            width_mm: Some(150.0),
            height_mm: Some(200.0),
            margin_top_mm: Some(10.0),
            margin_right_mm: Some(15.0),
            margin_bottom_mm: Some(20.0),
            margin_left_mm: Some(25.0),
            orientation: Some(PrintOrientation::Portrait),
            paper_format: None,
        }
        .to_page_spec();
        assert!((custom.width_pt - 150.0 * MM_TO_PT).abs() < 0.01);
        assert!((custom.height_pt - 200.0 * MM_TO_PT).abs() < 0.01);
        assert!((custom.margin_top_pt - 10.0 * MM_TO_PT).abs() < 0.01);
        assert!((custom.margin_right_pt - 15.0 * MM_TO_PT).abs() < 0.01);
        assert!((custom.margin_bottom_pt - 20.0 * MM_TO_PT).abs() < 0.01);
        assert!((custom.margin_left_pt - 25.0 * MM_TO_PT).abs() < 0.01);
    }

    #[test]
    fn page_setup_rotates_dimensions_and_asymmetric_margins_for_all_orientations() {
        let base = PortalPageSetup {
            width_mm: Some(210.0),
            height_mm: Some(297.0),
            margin_top_mm: Some(10.0),
            margin_right_mm: Some(20.0),
            margin_bottom_mm: Some(30.0),
            margin_left_mm: Some(40.0),
            orientation: None,
            paper_format: None,
        };
        let t = 10.0 * MM_TO_PT;
        let r = 20.0 * MM_TO_PT;
        let b = 30.0 * MM_TO_PT;
        let l = 40.0 * MM_TO_PT;
        let w = 210.0 * MM_TO_PT;
        let h = 297.0 * MM_TO_PT;

        let rev_portrait = PortalPageSetup {
            orientation: Some(PrintOrientation::ReversePortrait),
            ..base.clone()
        }
        .to_page_spec();
        assert!((rev_portrait.width_pt - w).abs() < 0.01);
        assert!((rev_portrait.height_pt - h).abs() < 0.01);
        assert!((rev_portrait.margin_top_pt - b).abs() < 0.01);
        assert!((rev_portrait.margin_right_pt - l).abs() < 0.01);
        assert!((rev_portrait.margin_bottom_pt - t).abs() < 0.01);
        assert!((rev_portrait.margin_left_pt - r).abs() < 0.01);

        let landscape = PortalPageSetup {
            orientation: Some(PrintOrientation::Landscape),
            ..base.clone()
        }
        .to_page_spec();
        assert!((landscape.width_pt - h).abs() < 0.01);
        assert!((landscape.height_pt - w).abs() < 0.01);
        assert!((landscape.margin_top_pt - l).abs() < 0.01);
        assert!((landscape.margin_right_pt - t).abs() < 0.01);
        assert!((landscape.margin_bottom_pt - r).abs() < 0.01);
        assert!((landscape.margin_left_pt - b).abs() < 0.01);

        let rev_landscape = PortalPageSetup {
            orientation: Some(PrintOrientation::ReverseLandscape),
            ..base
        }
        .to_page_spec();
        assert!((rev_landscape.width_pt - h).abs() < 0.01);
        assert!((rev_landscape.height_pt - w).abs() < 0.01);
        assert!((rev_landscape.margin_top_pt - r).abs() < 0.01);
        assert!((rev_landscape.margin_right_pt - b).abs() < 0.01);
        assert!((rev_landscape.margin_bottom_pt - l).abs() < 0.01);
        assert!((rev_landscape.margin_left_pt - t).abs() < 0.01);
    }

    #[test]
    fn page_setup_respects_borderless_zero_margins_and_sanitizes_invalid_values() {
        let borderless = PortalPageSetup {
            width_mm: Some(210.0),
            height_mm: Some(297.0),
            margin_top_mm: Some(0.0),
            margin_right_mm: Some(0.0),
            margin_bottom_mm: Some(0.0),
            margin_left_mm: Some(0.0),
            orientation: Some(PrintOrientation::Portrait),
            paper_format: None,
        }
        .to_page_spec();
        assert_eq!(borderless.margin_top_pt, 0.0);
        assert_eq!(borderless.margin_right_pt, 0.0);
        assert_eq!(borderless.margin_bottom_pt, 0.0);
        assert_eq!(borderless.margin_left_pt, 0.0);

        let bad_margins = PortalPageSetup {
            width_mm: Some(210.0),
            height_mm: Some(297.0),
            margin_top_mm: Some(f64::NAN),
            margin_right_mm: Some(-10.0),
            margin_bottom_mm: Some(500.0),
            margin_left_mm: Some(500.0),
            orientation: Some(PrintOrientation::Portrait),
            paper_format: None,
        }
        .to_page_spec();
        assert!(bad_margins.content_width() > 0.0);
        assert!(bad_margins.content_height() > 0.0);
        assert!(
            inkmark_export::export_pdf(
                "hi",
                &ExportOptions::default(),
                &PdfOptions {
                    page: bad_margins,
                    ..PdfOptions::default()
                }
            )
            .is_ok()
        );

        let bad_dims = PortalPageSetup {
            width_mm: Some(f64::INFINITY),
            height_mm: Some(-5.0),
            ..Default::default()
        }
        .to_page_spec();
        assert_eq!(bad_dims, PageSpec::letter());
    }

    #[test]
    fn page_setup_falls_back_to_pwg_paper_format_names_and_dimensions() {
        let iso_a4 = PortalPageSetup {
            paper_format: Some("iso_a4".to_owned()),
            ..Default::default()
        }
        .to_page_spec();
        assert!((iso_a4.width_pt - 210.0 * MM_TO_PT).abs() < 0.01);
        assert!((iso_a4.height_pt - 297.0 * MM_TO_PT).abs() < 0.01);

        let na_letter = PortalPageSetup {
            paper_format: Some("na_letter".to_owned()),
            ..Default::default()
        }
        .to_page_spec();
        assert!((na_letter.width_pt - 612.0).abs() < 0.1);
        assert!((na_letter.height_pt - 792.0).abs() < 0.1);

        let pwg_suffix = PortalPageSetup {
            paper_format: Some("iso_a4_210x297mm".to_owned()),
            ..Default::default()
        }
        .to_page_spec();
        assert!((pwg_suffix.width_pt - 210.0 * MM_TO_PT).abs() < 0.01);
        assert!((pwg_suffix.height_pt - 297.0 * MM_TO_PT).abs() < 0.01);

        let custom_suffix = PortalPageSetup {
            paper_format: Some("custom_card_100x150mm".to_owned()),
            ..Default::default()
        }
        .to_page_spec();
        assert!((custom_suffix.width_pt - 100.0 * MM_TO_PT).abs() < 0.01);
        assert!((custom_suffix.height_pt - 150.0 * MM_TO_PT).abs() < 0.01);

        let unknown = PortalPageSetup {
            paper_format: Some("mystery_paper".to_owned()),
            ..Default::default()
        }
        .to_page_spec();
        assert_eq!(unknown, PageSpec::letter());
    }

    #[test]
    fn request_handle_path_validates_sender_and_token() {
        assert_eq!(
            request_handle_path(":1.42", "inkmark_print_1").unwrap(),
            "/org/freedesktop/portal/desktop/request/1_42/inkmark_print_1"
        );
        assert!(request_handle_path("", "tok").is_err());
        assert!(request_handle_path(":", "tok").is_err());
        assert!(request_handle_path(":1.42", "").is_err());
        assert!(request_handle_path(":1.42", "bad/token").is_err());
        assert!(request_handle_path(":1.42", "bad-token").is_err());
        assert!(request_handle_path(":1/42", "tok").is_err());
    }

    #[test]
    fn classify_dbus_error_maps_missing_backends_only_during_connect_or_prepare() {
        let missing = [
            ("org.freedesktop.DBus.Error.ServiceUnknown", "not provided"),
            ("org.freedesktop.DBus.Error.NameHasNoOwner", "no owner"),
            ("org.freedesktop.DBus.Error.UnknownInterface", "missing"),
            ("org.freedesktop.DBus.Error.UnknownMethod", "no method"),
            ("org.freedesktop.DBus.Error.UnknownObject", "no object"),
            ("org.freedesktop.DBus.Error.UnknownProperty", "no prop"),
            (
                "org.freedesktop.DBus.Error.InvalidArgs",
                "No such interface \"org.freedesktop.portal.Print\"",
            ),
            ("org.freedesktop.DBus.Error.Spawn.ExecFailed", "exec failed"),
            ("org.freedesktop.portal.Error.NotFound", "not found"),
        ];
        for (name, msg) in missing {
            assert!(
                matches!(
                    classify_dbus_error(Some(name), msg, PortalPhase::ConnectOrPrepare),
                    PortalError::NoBackend(_)
                ),
                "expected NoBackend for {name} ({msg})"
            );
            assert!(
                matches!(
                    classify_dbus_error(Some(name), msg, PortalPhase::Print),
                    PortalError::Failed(_)
                ),
                "expected Failed during Print phase for {name}"
            );
        }

        assert!(matches!(
            classify_dbus_error(
                Some("org.freedesktop.DBus.Error.InvalidArgs"),
                "bad option value",
                PortalPhase::ConnectOrPrepare,
            ),
            PortalError::Failed(_)
        ));
        assert!(matches!(
            classify_dbus_error(
                Some("org.freedesktop.DBus.Error.AccessDenied"),
                "denied",
                PortalPhase::ConnectOrPrepare,
            ),
            PortalError::Failed(_)
        ));
    }

    struct FakePortal {
        prepare_result: Option<Result<PreparedPrint, PortalError>>,
        print_result: Result<(), PortalError>,
        prepare_calls: Vec<(String, Option<String>)>,
        print_calls: Vec<(String, Vec<u8>, u32)>,
    }

    impl PrintPortal for FakePortal {
        fn prepare_print(
            &mut self,
            title: &str,
            output_basename: Option<&str>,
        ) -> Result<PreparedPrint, PortalError> {
            self.prepare_calls
                .push((title.to_owned(), output_basename.map(str::to_owned)));
            self.prepare_result
                .take()
                .expect("prepare_result already consumed")
        }

        fn print(&mut self, title: &str, pdf_bytes: &[u8], token: u32) -> Result<(), PortalError> {
            self.print_calls
                .push((title.to_owned(), pdf_bytes.to_vec(), token));
            self.print_result.clone()
        }
    }

    fn sample_job() -> PrintJob {
        PrintJob {
            tab_id: 7,
            title: "Print notes.md".to_owned(),
            output_basename: Some("notes".to_owned()),
            markdown: "# Hello\n\nPrintable body.\n".to_owned(),
            base_dir: None,
            fallback_title: Some("notes".to_owned()),
        }
    }

    fn extract_pdf_media_box(pdf: &[u8]) -> Option<(f32, f32)> {
        let text = String::from_utf8_lossy(pdf);
        let start = text.find("/MediaBox")?;
        let rest = &text[start..];
        let open = rest.find('[')?;
        let close = rest[open + 1..].find(']')?;
        let nums: Vec<f32> = rest[open + 1..open + 1 + close]
            .split_whitespace()
            .filter_map(|part| part.parse::<f32>().ok())
            .collect();
        if nums.len() == 4 {
            Some((nums[2] - nums[0], nums[3] - nums[1]))
        } else {
            None
        }
    }

    #[test]
    fn run_print_job_happy_path_renders_landscape_pdf_with_token() {
        let landscape_page = PortalPageSetup {
            width_mm: Some(210.0),
            height_mm: Some(297.0),
            margin_top_mm: Some(12.0),
            margin_right_mm: Some(14.0),
            margin_bottom_mm: Some(16.0),
            margin_left_mm: Some(18.0),
            orientation: Some(PrintOrientation::Landscape),
            paper_format: None,
        }
        .to_page_spec();

        let mut portal = FakePortal {
            prepare_result: Some(Ok(PreparedPrint {
                page: landscape_page,
                token: 42,
            })),
            print_result: Ok(()),
            prepare_calls: Vec::new(),
            print_calls: Vec::new(),
        };

        let outcome = run_print_job(&mut portal, &sample_job());
        assert_eq!(outcome, PrintOutcome::Printed);
        assert_eq!(
            portal.prepare_calls,
            vec![("Print notes.md".to_owned(), Some("notes".to_owned()))]
        );
        assert_eq!(portal.print_calls.len(), 1);
        let (title, pdf_bytes, token) = &portal.print_calls[0];
        assert_eq!(title, "Print notes.md");
        assert_eq!(*token, 42);
        assert!(pdf_bytes.starts_with(b"%PDF-"), "missing PDF header");

        let (w, h) = extract_pdf_media_box(pdf_bytes).expect("MediaBox in generated PDF");
        assert!(
            w > h,
            "expected landscape PDF (width > height), got {w}x{h}"
        );
        assert!((w - 297.0 * MM_TO_PT).abs() < 0.5, "got width {w}");
        assert!((h - 210.0 * MM_TO_PT).abs() < 0.5, "got height {h}");

        let portrait_pdf = inkmark_export::export_pdf(
            &sample_job().markdown,
            &ExportOptions::default(),
            &PdfOptions {
                page: PageSpec::a4(),
                ..PdfOptions::default()
            },
        )
        .unwrap();
        let (pw, ph) = extract_pdf_media_box(&portrait_pdf).expect("MediaBox in portrait PDF");
        assert!(ph > pw, "expected portrait PDF, got {pw}x{ph}");
    }

    #[test]
    fn run_print_job_stops_before_print_on_cancel_or_no_backend_and_surfaces_print_errors() {
        let mut cancelled = FakePortal {
            prepare_result: Some(Err(PortalError::Cancelled)),
            print_result: Ok(()),
            prepare_calls: Vec::new(),
            print_calls: Vec::new(),
        };
        assert_eq!(
            run_print_job(&mut cancelled, &sample_job()),
            PrintOutcome::Cancelled
        );
        assert!(cancelled.print_calls.is_empty());

        let mut no_backend = FakePortal {
            prepare_result: Some(Err(PortalError::NoBackend("missing".to_owned()))),
            print_result: Ok(()),
            prepare_calls: Vec::new(),
            print_calls: Vec::new(),
        };
        assert_eq!(
            run_print_job(&mut no_backend, &sample_job()),
            PrintOutcome::NoBackend {
                detail: "missing".to_owned()
            }
        );
        assert!(no_backend.print_calls.is_empty());

        let mut print_fail = FakePortal {
            prepare_result: Some(Ok(PreparedPrint {
                page: PageSpec::letter(),
                token: 9,
            })),
            print_result: Err(PortalError::Failed("spooler error".to_owned())),
            prepare_calls: Vec::new(),
            print_calls: Vec::new(),
        };
        assert_eq!(
            run_print_job(&mut print_fail, &sample_job()),
            PrintOutcome::Failed("spooler error".to_owned())
        );
        assert_eq!(print_fail.print_calls.len(), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parse_prepare_print_results_reads_page_setup_settings_and_token() {
        use std::collections::HashMap;
        use zbus::zvariant::{OwnedValue, Value};

        let mut page_setup: HashMap<String, OwnedValue> = HashMap::new();
        page_setup.insert("Width".to_owned(), OwnedValue::from(210.0f64));
        page_setup.insert("Height".to_owned(), OwnedValue::from(297.0f64));
        page_setup.insert("MarginTop".to_owned(), OwnedValue::from(10.0f64));
        page_setup.insert("MarginRight".to_owned(), OwnedValue::from(15.0f64));
        page_setup.insert("MarginBottom".to_owned(), OwnedValue::from(20.0f64));
        page_setup.insert("MarginLeft".to_owned(), OwnedValue::from(25.0f64));
        page_setup.insert(
            "Orientation".to_owned(),
            OwnedValue::try_from(Value::from("landscape")).unwrap(),
        );

        let mut results: HashMap<String, OwnedValue> = HashMap::new();
        results.insert("token".to_owned(), OwnedValue::from(77u32));
        results.insert(
            "page-setup".to_owned(),
            OwnedValue::try_from(Value::from(page_setup)).unwrap(),
        );

        let parsed = portal::parse_prepare_print_results(&results).expect("valid prepare results");
        assert_eq!(parsed.token, 77);
        assert!((parsed.page.width_pt - 297.0 * MM_TO_PT).abs() < 0.01);
        assert!((parsed.page.height_pt - 210.0 * MM_TO_PT).abs() < 0.01);
        assert!((parsed.page.margin_top_pt - 25.0 * MM_TO_PT).abs() < 0.01);
        assert!((parsed.page.margin_right_pt - 10.0 * MM_TO_PT).abs() < 0.01);
        assert!((parsed.page.margin_bottom_pt - 15.0 * MM_TO_PT).abs() < 0.01);
        assert!((parsed.page.margin_left_pt - 20.0 * MM_TO_PT).abs() < 0.01);

        let mut settings: HashMap<String, OwnedValue> = HashMap::new();
        settings.insert(
            "paper-width".to_owned(),
            OwnedValue::try_from(Value::from("148")).unwrap(),
        );
        settings.insert(
            "paper-height".to_owned(),
            OwnedValue::try_from(Value::from("210")).unwrap(),
        );
        settings.insert(
            "orientation".to_owned(),
            OwnedValue::try_from(Value::from("reverse-portrait")).unwrap(),
        );
        settings.insert(
            "paper-format".to_owned(),
            OwnedValue::try_from(Value::from("iso_a5")).unwrap(),
        );
        let mut fallback_results: HashMap<String, OwnedValue> = HashMap::new();
        fallback_results.insert("token".to_owned(), OwnedValue::from(88u32));
        fallback_results.insert(
            "settings".to_owned(),
            OwnedValue::try_from(Value::from(settings)).unwrap(),
        );
        let fallback =
            portal::parse_prepare_print_results(&fallback_results).expect("valid settings results");
        assert_eq!(fallback.token, 88);
        assert!((fallback.page.width_pt - 148.0 * MM_TO_PT).abs() < 0.01);
        assert!((fallback.page.height_pt - 210.0 * MM_TO_PT).abs() < 0.01);

        let mut malformed_setup: HashMap<String, OwnedValue> = HashMap::new();
        malformed_setup.insert("token".to_owned(), OwnedValue::from(99u32));
        malformed_setup.insert("page-setup".to_owned(), OwnedValue::from(123u32));
        let safe =
            portal::parse_prepare_print_results(&malformed_setup).expect("valid token fallback");
        assert_eq!(safe.token, 99);
        assert_eq!(safe.page, PageSpec::letter());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parse_prepare_print_results_rejects_missing_or_wrong_type_token_without_printing() {
        use std::collections::HashMap;
        use zbus::zvariant::{OwnedValue, Value};

        let mut missing_token: HashMap<String, OwnedValue> = HashMap::new();
        let mut page_setup: HashMap<String, OwnedValue> = HashMap::new();
        page_setup.insert("Width".to_owned(), OwnedValue::from(210.0f64));
        page_setup.insert("Height".to_owned(), OwnedValue::from(297.0f64));
        missing_token.insert(
            "page-setup".to_owned(),
            OwnedValue::try_from(Value::from(page_setup)).unwrap(),
        );

        let missing_err = portal::parse_prepare_print_results(&missing_token);
        assert!(
            matches!(missing_err, Err(PortalError::Failed(_))),
            "expected Failed when PreparePrint omits token, got {missing_err:?}"
        );
        let mut missing_portal = FakePortal {
            prepare_result: Some(missing_err),
            print_result: Ok(()),
            prepare_calls: Vec::new(),
            print_calls: Vec::new(),
        };
        assert!(matches!(
            run_print_job(&mut missing_portal, &sample_job()),
            PrintOutcome::Failed(_)
        ));
        assert!(
            missing_portal.print_calls.is_empty(),
            "Print must not be called when PreparePrint omits token"
        );

        let mut wrong_type_token: HashMap<String, OwnedValue> = HashMap::new();
        wrong_type_token.insert(
            "token".to_owned(),
            OwnedValue::try_from(Value::from("not-a-u32")).unwrap(),
        );
        let wrong_type_err = portal::parse_prepare_print_results(&wrong_type_token);
        assert!(
            matches!(wrong_type_err, Err(PortalError::Failed(_))),
            "expected Failed when PreparePrint token has wrong type, got {wrong_type_err:?}"
        );
        let mut wrong_type_portal = FakePortal {
            prepare_result: Some(wrong_type_err),
            print_result: Ok(()),
            prepare_calls: Vec::new(),
            print_calls: Vec::new(),
        };
        assert!(matches!(
            run_print_job(&mut wrong_type_portal, &sample_job()),
            PrintOutcome::Failed(_)
        ));
        assert!(
            wrong_type_portal.print_calls.is_empty(),
            "Print must not be called when PreparePrint token has wrong type"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pdf_to_readonly_fd_reads_exact_bytes_from_start_and_rejects_writes() {
        use std::fs::File;
        use std::io::{Read, Write};

        let payload = b"%PDF-1.7\n1 0 obj\n<<>>\nendobj\n%%EOF\n";
        let fd = portal::pdf_to_readonly_fd(payload).expect("create readonly fd");
        let mut file = File::from(fd);

        let mut read_back = Vec::new();
        file.read_to_end(&mut read_back)
            .expect("read from offset 0");
        assert_eq!(read_back, payload);

        let write_err = file.write(b"mutated");
        assert!(
            write_err.is_err(),
            "writes to readonly print FD must fail, got {write_err:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pdf_to_unlinked_temp_fd_reads_exact_bytes_from_start_and_rejects_writes() {
        use std::fs::File;
        use std::io::{Read, Seek, Write};

        let payload = b"%PDF-1.7\n1 0 obj\n<< /Type /Catalog >>\nendobj\n%%EOF\n";
        let fd = portal::pdf_to_unlinked_temp_fd(payload).expect("create unlinked temp fd");
        let mut file = File::from(fd);

        assert_eq!(
            file.stream_position().expect("query initial offset"),
            0,
            "temp print FD must start at offset 0"
        );

        let mut read_back = Vec::new();
        file.read_to_end(&mut read_back)
            .expect("read temp print FD from offset 0");
        assert_eq!(read_back, payload);

        let write_err = file.write(b"mutated");
        assert!(
            write_err.is_err(),
            "writes to unlinked temp print FD must fail, got {write_err:?}"
        );
    }
}

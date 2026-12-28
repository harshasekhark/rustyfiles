//! Phone Drop: files and text between this PC and a phone (Android or iPhone) through the phone's own browser, no app on the
//! phone. The user starts it from a folder's menu ("Send to phone…" on files, "Receive from phone…" on the folder): a small window
//! shows a QR code, the phone's camera opens the page, and from there photos and files go into that folder and text goes to the
//! clipboard; the files the user shared and the text the user offers go the other way.
//!
//! Nothing runs until the user starts it, it ends when the window's Stop is pressed or after half an hour unused, and it never
//! connects anywhere: the server only answers devices of this network that know the session's secret (`server.rs`).

mod qr;
mod server;

use std::path::PathBuf;

use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui::*;
use rf_ui::look::Popup;
use rf_ui::{FluentBuilder as _, Icon, IconName as L, h_flex, tokens::icon, v_flex};

use crate::t;
use crate::theme::Palette;

const WINDOW_W: f32 = 340.;
const WINDOW_H: f32 = 610.;
/// One module of the code on screen, and the light border the standard asks for around it (four modules).
const MODULE: f32 = 5.;
const QUIET: usize = 4;

/// `bytes` random bytes from the system's generator as hex; `None` when the generator fails (then nothing starts).
pub(crate) fn random_hex(bytes: usize) -> Option<String> {
    let raw = rf_win::helper::secret()?;
    Some(raw.iter().take(bytes.min(raw.len())).map(|b| format!("{b:02x}")).collect())
}

struct Session {
    server: server::Server,
    url: String,
    qr: qr::Qr,
    inbox: PathBuf,
    received: Vec<PathBuf>,
    /// The texts the phone sent, newest last.
    texts: Vec<String>,
    offered_text: bool,
}

#[derive(Default)]
pub struct PhoneDrop {
    session: Option<Session>,
    problem: Option<String>,
    window: Option<WindowHandle<DropView>>,
    events: Option<mpsc::UnboundedSender<server::Event>>,
}

impl Global for PhoneDrop {}

/// At start, in the main process: the channel the server's threads speak through. Nothing listens yet.
pub(crate) fn init(cx: &mut App) {
    let (tx, mut rx) = mpsc::unbounded::<server::Event>();
    cx.set_global(PhoneDrop { events: Some(tx), ..Default::default() });
    cx.spawn(async move |cx| {
        while let Some(ev) = rx.next().await {
            cx.update(|cx| on_event(ev, cx));
        }
    })
    .detach();
}

/// The folder menu's entries: send the selected files (they also receive into `dir`), or only receive into `dir`.
pub(crate) fn send_item(dir: PathBuf, items: Vec<PathBuf>) -> crate::fluent_menu::Item {
    crate::fluent_menu::Item::action(t!("Telefona gönder…"), crate::fluent_menu::MenuIcon::Lucide(L::Send), move |_, cx| open(dir.clone(), items.clone(), cx))
}

pub(crate) fn receive_item(dir: PathBuf) -> crate::fluent_menu::Item {
    crate::fluent_menu::Item::action(t!("Telefondan al…"), crate::fluent_menu::MenuIcon::Lucide(L::Inbox), move |_, cx| open(dir.clone(), Vec::new(), cx))
}

/// Starts a session receiving into `inbox` (or keeps the running one when it receives there already) and shares `share` in it.
pub(crate) fn open(inbox: PathBuf, share: Vec<PathBuf>, cx: &mut App) {
    if cx.try_global::<PhoneDrop>().is_none() {
        return;
    }
    let same = cx.global::<PhoneDrop>().session.as_ref().is_some_and(|s| s.inbox == inbox);
    if !same {
        stop(cx);
        let started = start(inbox, cx);
        let pd = cx.global_mut::<PhoneDrop>();
        match started {
            Ok(s) => {
                pd.session = Some(s);
                pd.problem = None;
            }
            Err(e) => {
                log::warn!("phone drop: {e}");
                pd.problem = Some(e);
            }
        }
    }
    if let Some(s) = cx.global::<PhoneDrop>().session.as_ref() {
        s.server.share(&share);
    }
    show_window(cx);
}

fn start(inbox: PathBuf, cx: &mut App) -> Result<Session, String> {
    let Some(tx) = cx.global::<PhoneDrop>().events.clone() else { return Err("not ready".into()) };
    if !inbox.is_dir() {
        return Err(t!("Bu klasöre dosya alınamaz.").to_string());
    }
    // the PC's address on its network, from Windows' table of adapters (no packet is sent to find it)
    let ip = rf_win::netprobe::lan_ipv4().ok_or_else(|| t!("Bu bilgisayar yerel bir ağa (Wi-Fi ya da kablo) bağlı değil.").to_string())?;
    let token = random_hex(16).ok_or("no random numbers")?;
    let pc = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "PC".into());
    let server = server::Server::start(token.clone(), inbox.clone(), pc, false, move |e| {
        let _ = tx.unbounded_send(e);
    })
    .map_err(|e| e.to_string())?;
    let url = format!("http://{ip}:{}/{token}/", server.port);
    let qr = qr::encode(url.as_bytes()).ok_or("link too long")?;
    Ok(Session { server, url, qr, inbox, received: Vec::new(), texts: Vec::new(), offered_text: false })
}

pub(crate) fn stop(cx: &mut App) {
    if !cx.has_global::<PhoneDrop>() {
        return;
    }
    let pd = cx.global_mut::<PhoneDrop>();
    if let Some(s) = pd.session.take() {
        s.server.stop();
    }
    pd.problem = None;
    if let Some(w) = pd.window.take() {
        let _ = w.update(cx, |_, window, _| window.remove_window());
    }
}

/// A button of the window itself: the session stops and the window is closed here, since a window cannot be updated from
/// inside its own click (`stop` reaches it through its handle, which is busy then).
fn close_from_inside(window: &mut Window, cx: &mut App) {
    if cx.has_global::<PhoneDrop>() {
        cx.global_mut::<PhoneDrop>().window = None;
    }
    stop(cx);
    window.remove_window();
}

fn on_event(ev: server::Event, cx: &mut App) {
    if !cx.has_global::<PhoneDrop>() {
        return;
    }
    let pd = cx.global_mut::<PhoneDrop>();
    let Some(s) = pd.session.as_mut() else { return };
    match ev {
        server::Event::Received { path, .. } => s.received.push(path),
        server::Event::Text(text) => {
            s.texts.push(text.clone());
            if s.texts.len() > 5 {
                s.texts.remove(0);
            }
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
        server::Event::Visitor(_) => {}
        server::Event::Idle => {
            stop(cx);
            return;
        }
    }
    redraw(cx);
}

fn redraw(cx: &mut App) {
    if let Some(w) = cx.try_global::<PhoneDrop>().and_then(|pd| pd.window) {
        let _ = w.update(cx, |_, window, _| window.refresh());
    }
}

fn show_window(cx: &mut App) {
    if let Some(w) = cx.global::<PhoneDrop>().window {
        if w.update(cx, |_, window, _| window.activate_window()).is_ok() {
            redraw(cx);
            return;
        }
    }
    let Some(display) = cx.primary_display() else { return };
    let area = display.visible_bounds();
    let origin = point(area.origin.x + area.size.width - px(WINDOW_W + 16.), area.origin.y + area.size.height - px(WINDOW_H + 16.));
    let surface = crate::theme::popup(cx, false, false);
    let opts = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(origin, size(px(WINDOW_W), px(WINDOW_H))))),
        display_id: Some(display.id()),
        titlebar: None,
        focus: true,
        show: true,
        kind: WindowKind::PopUp,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        window_background: surface.background(false),
        ..Default::default()
    };
    // (the window opens through a task: a second ask in between must not make a second window)
    static OPENING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if OPENING.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return;
    }
    let opened = cx.open_window(opts, move |window, cx| {
        let dark = Palette::for_window(window).dark;
        crate::theme::style_popup(window, cx, dark, false);
        cx.new(|_| DropView { surface })
    });
    cx.spawn(async move |cx| {
        let result = opened.await;
        OPENING.store(false, std::sync::atomic::Ordering::Release);
        match result {
            Ok(w) => {
                let _ = cx.update(|cx| {
                    // (stopped meanwhile: the window goes again)
                    if cx.global::<PhoneDrop>().session.is_none() && cx.global::<PhoneDrop>().problem.is_none() {
                        let _ = w.update(cx, |_, window, _| window.remove_window());
                    } else {
                        cx.global_mut::<PhoneDrop>().window = Some(w);
                    }
                });
            }
            Err(e) => log::warn!("phone drop: window: {e:#}"),
        }
    })
    .detach();
}

struct DropView {
    surface: Popup,
}

fn small_button(id: &'static str, p: &Palette, label: &str, run: impl Fn(&mut Window, &mut App) + 'static) -> AnyElement {
    crate::settings_view::button(id, p, label.to_string(), run)
}

fn code_view(qr: &qr::Qr) -> AnyElement {
    let n = qr.size + 2 * QUIET;
    let rows = (0..n).map(|y| {
        h_flex().children((0..n).map(move |x| {
            let inside = (QUIET..QUIET + qr.size).contains(&x) && (QUIET..QUIET + qr.size).contains(&y);
            let dark = inside && qr.dark(x - QUIET, y - QUIET);
            div().size(px(MODULE)).bg(if dark { black() } else { white() })
        }))
    });
    v_flex().flex_none().rounded(px(6.)).overflow_hidden().children(rows).into_any_element()
}

impl Render for DropView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        let pd = cx.global::<PhoneDrop>();
        let header = h_flex()
            .gap_2()
            .items_center()
            .child(Icon::new(L::Send).size(icon::MD).text_color(p.accent))
            .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(t!("Telefonla aktarım")))
            .child(
                div()
                    .id("pd-close")
                    .ml_auto()
                    .size(px(24.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(crate::theme::RADIUS_SM)
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .tooltip(|_, cx| rf_ui::tooltip::label(t!("Durdur ve kapat"), cx))
                    .child(Icon::new(L::X).size(icon::SM).text_color(p.text_secondary))
                    .on_click(|_, window, cx| close_from_inside(window, cx)),
            );
        let mut body = v_flex().w_full().p_4().gap_2().child(header);
        match (&pd.session, &pd.problem) {
            (Some(s), _) => {
                let visitors = s.server.visitors();
                let shared = s.server.shared_names();
                let folder = s.inbox.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| s.inbox.to_string_lossy().into_owned());
                let url = s.url.clone();
                let inbox = s.inbox.clone();
                body = body
                    .child(div().text_xs().text_color(p.text_secondary).whitespace_normal().child(t!(
                        "Telefonun kamerasıyla kodu okutun. Telefon bu bilgisayarla aynı Wi-Fi ağında olmalı; uygulama gerekmez."
                    )))
                    .child(h_flex().justify_center().py_1().child(code_view(&s.qr)))
                    .child(div().text_xs().text_color(p.text_secondary).overflow_hidden().text_ellipsis().whitespace_nowrap().child(s.url.clone()))
                    .child(
                        div().text_xs().font_weight(FontWeight::SEMIBOLD).child(if visitors == 0 {
                            t!("Telefon bekleniyor…").to_string()
                        } else {
                            format!("{} {visitors}", t!("Bağlı cihaz:"))
                        }),
                    )
                    .child(div().text_xs().whitespace_normal().child(format!("{} {folder}", t!("Gelen dosyalar şuraya kaydedilir:"))))
                    .when(!s.received.is_empty(), |d| {
                        let last = s.received.last().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        d.child(div().text_xs().text_color(p.accent).whitespace_normal().child(format!("{} {} · {last}", t!("Alınan dosya:"), s.received.len())))
                    })
                    .when(!shared.is_empty(), |d| {
                        let names = if shared.len() <= 3 { shared.join(", ") } else { format!("{}, +{}", shared[..3].join(", "), shared.len() - 3) };
                        d.child(div().text_xs().whitespace_normal().child(format!("{} {names}", t!("Telefona açık:"))))
                    })
                    .when_some(s.texts.last(), |d, text| {
                        let shown: String = text.chars().take(120).collect();
                        d.child(div().text_xs().whitespace_normal().child(format!("{} “{shown}”", t!("Telefondan gelen metin panoya kopyalandı:"))))
                    })
                    .when(s.offered_text, |d| d.child(div().text_xs().text_color(p.text_secondary).child(t!("Pano metni telefonda gösteriliyor."))))
                    .child(
                        h_flex()
                            .mt_1()
                            .gap_2()
                            .flex_wrap()
                            .child(small_button("pd-copy", &p, t!("Bağlantıyı kopyala"), move |_, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(url.clone()));
                            }))
                            .child(small_button("pd-text", &p, t!("Pano metnini gönder"), |_, cx| offer_clipboard(cx)))
                            .child(small_button("pd-open", &p, t!("Klasörü aç"), move |_, cx| {
                                crate::workspace::route_ipc_shown(inbox.to_string_lossy().into_owned(), cx);
                            }))
                            .child(small_button("pd-stop", &p, t!("Durdur"), |window, cx| close_from_inside(window, cx))),
                    )
                    .child(div().text_xs().text_color(p.text_secondary).whitespace_normal().child(t!(
                        "Bu kodu gören herkes, siz durdurana kadar bu ağdan dosya gönderebilir. Aktarım şifresizdir: yalnızca güvendiğiniz ağlarda kullanın. Yarım saat kullanılmazsa kendiliğinden durur."
                    )));
            }
            (None, problem) => {
                let why = problem.clone().unwrap_or_default();
                body = body
                    .child(div().text_sm().whitespace_normal().child(t!("Telefonla aktarım başlatılamadı.")))
                    .child(div().text_xs().text_color(p.text_secondary).whitespace_normal().child(why))
                    .child(h_flex().child(small_button("pd-close2", &p, t!("Kapat"), |window, cx| close_from_inside(window, cx))));
            }
        }
        div().size_full().bg(p.popup_fill(self.surface, None)).text_color(p.text).child(body)
    }
}

/// Offers the clipboard's text to the phone's page.
fn offer_clipboard(cx: &mut App) {
    let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()).filter(|t| !t.trim().is_empty()) else { return };
    let Some(s) = cx.global_mut::<PhoneDrop>().session.as_mut() else { return };
    s.server.offer_text(text);
    s.offered_text = true;
    redraw(cx);
}

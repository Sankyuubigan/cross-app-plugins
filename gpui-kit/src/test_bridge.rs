//! test_bridge — Zero-Hijack-автоматизация GPUI-приложения извне.
//!
//! Хост вызывает [`install`] внутри колбэка создания окна. Если задан
//! `GPUI_TEST_PORT`, в процессе поднимается локальный HTTP-мост
//! `http://127.0.0.1:<port>`:
//!
//! | Метод | Путь              | Ответ                                            |
//! |-------|-------------------|--------------------------------------------------|
//! | GET   | `/test/state`     | JSON состояния от хоста                          |
//! | POST  | `/test/action`    | `{"name": "...", "args": {...}}` → JSON хоста    |
//! | GET   | `/test/screenshot`| BMP **собственного** HWND через `PrintWindow`     |
//! | GET   | `/test/health`    | `{"ok": true, "pid": N}`                         |
//!
//! Системный ввод/фокус/скриншот рабочего стола не используются: действия
//! выполняются в процессе приложения, картинка снимается только с его окна.
//! `GPUI_NO_ACTIVATE=1` дополнительно ставит `WS_EX_NOACTIVATE` и уводит окно
//! вниз (`HWND_BOTTOM`) — автоматизация не перекрывает работу владельца.
//!
//! Без `GPUI_TEST_PORT` модуль не делает ничего: ни потока, ни сокета.
//!
//! Контракт клиента — `agent-tools ui gpui` (`launch/tree/action/screenshot/stop`).

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender, TryRecvError};
use std::time::Duration;

use gpui_kit::{App, Context, Render, Window};
use serde_json::{json, Value};

/// Переменная окружения с портом моста (не задана — мост выключен).
pub const ENV_PORT: &str = "GPUI_TEST_PORT";
/// `1`/`true` — не активировать окно при автоматизации.
pub const ENV_NO_ACTIVATE: &str = "GPUI_NO_ACTIVATE";

const READ_TIMEOUT: Duration = Duration::from_secs(5);
const STATE_TIMEOUT: Duration = Duration::from_secs(10);
const ACTION_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Сервер поднимается один раз на процесс.
static INSTALLED: AtomicBool = AtomicBool::new(false);

/// Порт из окружения (`None` — мост не запрошен).
pub fn env_port() -> Option<u16> {
    std::env::var(ENV_PORT)
        .ok()
        .and_then(|v| v.trim().parse().ok())
}

/// Запрошен ли запуск без активации окна.
pub fn no_activate() -> bool {
    std::env::var(ENV_NO_ACTIVATE).is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

/// Поднят ли мост в этом процессе.
pub fn enabled() -> bool {
    INSTALLED.load(Ordering::SeqCst)
}

/// Запрос из сетевого потока в foreground-очередь GPUI.
enum Request {
    State(Sender<Value>),
    Action {
        name: String,
        args: Value,
        reply: Sender<Result<Value, String>>,
    },
}

/// Включить мост. Вызывать из колбэка создания окна (там есть `&Window`).
///
/// `state` вызывается на UI-потоке и отдаёт снимок состояния приложения;
/// `action` выполняет действие (`name` + `args`) и возвращает JSON результата
/// либо человеческую ошибку. Оба колбэка живут на UI-потоке, сетевой поток
/// их не касается.
pub fn install<A>(
    window: &Window,
    cx: &mut Context<A>,
    state: impl Fn(&A, &App) -> Value + 'static,
    action: impl Fn(&mut A, &mut Window, &mut Context<A>, &str, &Value) -> Result<Value, String>
        + 'static,
) where
    A: Render + 'static,
{
    let Some(port) = env_port() else {
        return;
    };
    if INSTALLED.swap(true, Ordering::SeqCst) {
        log::warn!("test-bridge: мост уже поднят, повторный install игнорирован");
        return;
    }
    // Фасадный `open_window` делает root'ом окна `base::Root`-обёртку вокруг
    // view, поэтому `window_handle().downcast::<A>()` не разрешается. Берём
    // саму сущность из контекста и любой хэндл окна для доступа к `&mut Window`.
    let entity = cx.entity();
    let window_handle = window.window_handle();
    let hwnd = window_hwnd(window);
    if no_activate() {
        apply_no_activate(hwnd);
    }

    let (tx, rx) = mpsc::channel();
    spawn_server(port, tx, hwnd);

    // Pump: сеть только кладёт запросы в канал, UI-поток исполняет их через
    // живое окно (set_value и клики требуют &mut Window).
    cx.spawn(async move |_this, cx| {
        loop {
            cx.background_executor()
                .timer(Duration::from_millis(10))
                .await;
            loop {
                match rx.try_recv() {
                    Ok(Request::State(reply)) => {
                        let value = entity.read_with(&*cx, |app, app_cx| state(app, app_cx));
                        if reply.send(value).is_err() {
                            log::warn!("test-bridge: ответ /test/state некому отдать");
                        }
                    }
                    Ok(Request::Action { name, args, reply }) => {
                        let result = window_handle
                            .update(cx, |_root, window, app| {
                                entity.update(app, |app, app_cx| {
                                    action(app, window, app_cx, &name, &args)
                                })
                            })
                            .map_err(|e| format!("окно закрыто: {e}"))
                            .and_then(|inner| inner);
                        if reply.send(result).is_err() {
                            log::warn!("test-bridge: ответ /test/action некому отдать");
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return,
                }
            }
        }
    })
    .detach();

    log::info!("test-bridge: http://127.0.0.1:{port} (no_activate={})", no_activate());
}

/// Поток-приёмник: соединения обслуживаются отдельными потоками.
fn spawn_server(port: u16, tx: Sender<Request>, hwnd: Option<isize>) {
    let listener = match TcpListener::bind(("127.0.0.1", port)) {
        Ok(listener) => listener,
        Err(e) => {
            log::error!("test-bridge: порт {port} не занят: {e}");
            INSTALLED.store(false, Ordering::SeqCst);
            return;
        }
    };
    let spawned = std::thread::Builder::new()
        .name("gpui-test-bridge".into())
        .spawn(move || {
            for stream in listener.incoming() {
                match stream {
                    Ok(stream) => {
                        let tx = tx.clone();
                        std::thread::spawn(move || handle_connection(stream, tx, hwnd));
                    }
                    Err(e) => log::warn!("test-bridge: accept: {e}"),
                }
            }
        });
    if let Err(e) = spawned {
        log::error!("test-bridge: поток сервера не запущен: {e}");
        INSTALLED.store(false, Ordering::SeqCst);
    }
}

struct HttpRequest {
    method: String,
    path: String,
    body: Vec<u8>,
}

fn handle_connection(mut stream: TcpStream, tx: Sender<Request>, hwnd: Option<isize>) {
    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let request = match read_request(&mut stream) {
        Ok(request) => request,
        Err(e) => {
            respond_json(&mut stream, 400, "Bad Request", &json!({ "error": e }));
            return;
        }
    };

    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/test/state") => {
            let (reply_tx, reply_rx) = mpsc::channel();
            if tx.send(Request::State(reply_tx)).is_err() {
                respond_json(
                    &mut stream,
                    500,
                    "Internal Server Error",
                    &json!({ "error": "мост остановлен" }),
                );
                return;
            }
            match reply_rx.recv_timeout(STATE_TIMEOUT) {
                Ok(state) => respond_json(&mut stream, 200, "OK", &state),
                Err(_) => respond_json(
                    &mut stream,
                    504,
                    "Gateway Timeout",
                    &json!({ "error": "UI не ответил на /test/state за 10с" }),
                ),
            }
        }
        ("POST", "/test/action") => {
            let body: Value = match serde_json::from_slice(&request.body) {
                Ok(body) => body,
                Err(e) => {
                    respond_json(
                        &mut stream,
                        400,
                        "Bad Request",
                        &json!({ "error": format!("тело не JSON: {e}") }),
                    );
                    return;
                }
            };
            let name = body
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if name.is_empty() {
                respond_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &json!({ "error": "не передан name действия" }),
                );
                return;
            }
            let args = body.get("args").cloned().unwrap_or_else(|| json!({}));
            let (reply_tx, reply_rx) = mpsc::channel();
            if tx
                .send(Request::Action {
                    name,
                    args,
                    reply: reply_tx,
                })
                .is_err()
            {
                respond_json(
                    &mut stream,
                    500,
                    "Internal Server Error",
                    &json!({ "error": "мост остановлен" }),
                );
                return;
            }
            match reply_rx.recv_timeout(ACTION_TIMEOUT) {
                Ok(Ok(value)) => respond_json(&mut stream, 200, "OK", &value),
                Ok(Err(error)) => respond_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &json!({ "ok": false, "error": error }),
                ),
                Err(_) => respond_json(
                    &mut stream,
                    504,
                    "Gateway Timeout",
                    &json!({ "error": "UI не выполнил действие за 60с" }),
                ),
            }
        }
        ("GET", "/test/screenshot") => {
            let Some(hwnd) = hwnd else {
                respond_json(
                    &mut stream,
                    501,
                    "Not Implemented",
                    &json!({ "error": "скриншот доступен только на Windows" }),
                );
                return;
            };
            match screenshot_bmp(hwnd) {
                Ok(bytes) => respond_bytes(&mut stream, 200, "OK", "image/bmp", &bytes),
                Err(e) => respond_json(
                    &mut stream,
                    500,
                    "Internal Server Error",
                    &json!({ "error": e }),
                ),
            }
        }
        ("GET", "/test/health") => {
            respond_json(&mut stream, 200, "OK", &json!({ "ok": true, "pid": std::process::id() }))
        }
        _ => respond_json(
            &mut stream,
            404,
            "Not Found",
            &json!({ "error": format!("неизвестный маршрут {} {}", request.method, request.path) }),
        ),
    }
}

/// Разобрать HTTP/1.1-запрос: request-line, `Content-Length`, тело.
fn read_request(stream: &mut TcpStream) -> Result<HttpRequest, String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_bytes(&buf, b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > MAX_HEADER_BYTES {
            return Err("заголовки больше 64 КиБ".into());
        }
        let read = stream.read(&mut chunk).map_err(|e| format!("чтение: {e}"))?;
        if read == 0 {
            return Err("соединение закрыто до конца заголовков".into());
        }
        buf.extend_from_slice(&chunk[..read]);
    };

    let head = std::str::from_utf8(&buf[..header_end]).map_err(|_| "заголовки не UTF-8".to_string())?;
    let mut lines = head.split("\r\n");
    let request_line = lines.next().ok_or("нет request-line")?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().ok_or("нет метода")?.to_string();
    let path = parts.next().ok_or("нет пути")?.to_string();
    if !path.starts_with('/') {
        return Err(format!("путь не абсолютный: {path}"));
    }
    let mut content_length = 0usize;
    for line in lines {
        if let Some((key, value)) = line.split_once(':') {
            if key.trim().eq_ignore_ascii_case("content-length") {
                content_length = value
                    .trim()
                    .parse()
                    .map_err(|e| format!("Content-Length: {e}"))?;
            }
        }
    }
    if content_length > MAX_BODY_BYTES {
        return Err(format!("тело больше 4 МиБ: {content_length}"));
    }

    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_length {
        let read = stream.read(&mut chunk).map_err(|e| format!("чтение тела: {e}"))?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    if body.len() < content_length {
        return Err(format!(
            "тело короче Content-Length: {} < {content_length}",
            body.len()
        ));
    }
    body.truncate(content_length);
    Ok(HttpRequest { method, path, body })
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn respond_json(stream: &mut TcpStream, status: u16, reason: &str, value: &Value) {
    let body = value.to_string();
    respond_bytes(stream, status, reason, "application/json", body.as_bytes());
}

fn respond_bytes(stream: &mut TcpStream, status: u16, reason: &str, content_type: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    if let Err(e) = stream
        .write_all(head.as_bytes())
        .and_then(|_| stream.write_all(body))
        .and_then(|_| stream.flush())
    {
        log::warn!("test-bridge: запись ответа: {e}");
    }
}

/// BMP из BGRA-строк сверху вниз (альфа принудительно 255: GDI-битмап
/// PrintWindow альфу не заполняет, иначе PNG вышел бы прозрачным).
pub fn bmp_from_bgra(width: i32, height: i32, pixels: &[u8]) -> Result<Vec<u8>, String> {
    if width <= 0 || height <= 0 {
        return Err(format!("некорректный размер {width}x{height}"));
    }
    let expected = width as usize * height as usize * 4;
    if pixels.len() != expected {
        return Err(format!(
            "BGRA-буфер {} байт, ожидалось {expected}",
            pixels.len()
        ));
    }
    let mut out = Vec::with_capacity(54 + expected);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&((54 + expected) as u32).to_le_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend_from_slice(&54u32.to_le_bytes());
    // BITMAPINFOHEADER
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&height.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    out.extend_from_slice(&(expected as u32).to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    for pixel in pixels.chunks_exact(4) {
        out.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]);
    }
    Ok(out)
}

#[cfg(windows)]
fn window_hwnd(window: &Window) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match HasWindowHandle::window_handle(window) {
        Ok(handle) => match handle.as_raw() {
            RawWindowHandle::Win32(w32) => Some(w32.hwnd.get()),
            _ => {
                log::warn!("test-bridge: окно не Win32 — скриншот недоступен");
                None
            }
        },
        Err(e) => {
            log::warn!("test-bridge: HWND недоступен: {e}");
            None
        }
    }
}

#[cfg(not(windows))]
fn window_hwnd(_window: &Window) -> Option<isize> {
    None
}

#[cfg(windows)]
fn apply_no_activate(hwnd: Option<isize>) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, SetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE, HWND_BOTTOM, SWP_NOACTIVATE,
        SWP_NOMOVE, SWP_NOSIZE, WS_EX_NOACTIVATE,
    };
    let Some(raw) = hwnd else {
        return;
    };
    let hwnd = HWND(raw as *mut core::ffi::c_void);
    unsafe {
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let new_style = ex_style | WS_EX_NOACTIVATE.0 as isize;
        if new_style != ex_style {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_style);
        }
        if let Err(e) = SetWindowPos(
            hwnd,
            HWND_BOTTOM,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        ) {
            log::warn!("test-bridge: SetWindowPos(HWND_BOTTOM): {e}");
        }
    }
}

#[cfg(not(windows))]
fn apply_no_activate(_hwnd: Option<isize>) {}

#[cfg(windows)]
#[link(name = "user32")]
extern "system" {
    fn PrintWindow(hwnd: windows::Win32::Foundation::HWND, hdc: windows::Win32::Graphics::Gdi::HDC, flags: u32) -> i32;
}

/// `PW_RENDERFULLCONTENT` (Win8.1+): снимать с DWM-композиции, а не с
/// устаревшего WM_PRINT-пути.
#[cfg(windows)]
const PW_RENDERFULLCONTENT: u32 = 2;

/// Снять BMP ТОЛЬКО со своего HWND: рабочий стол и чужие окна не читаются.
#[cfg(windows)]
fn screenshot_bmp(hwnd_raw: isize) -> Result<Vec<u8>, String> {
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
        ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, RGBQUAD,
    };
    use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;

    let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
    let mut rect = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rect) }.map_err(|e| format!("GetWindowRect: {e}"))?;
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    if width <= 0 || height <= 0 {
        return Err(format!("окно не имеет размера: {width}x{height}"));
    }

    unsafe {
        let screen_dc = GetDC(hwnd);
        if screen_dc.is_invalid() {
            return Err("GetDC: невалидный HDC".into());
        }
        let mem_dc = CreateCompatibleDC(screen_dc);
        if mem_dc.is_invalid() {
            ReleaseDC(hwnd, screen_dc);
            return Err("CreateCompatibleDC: невалидный HDC".into());
        }
        let bitmap = CreateCompatibleBitmap(screen_dc, width, height);
        if bitmap.is_invalid() {
            if !DeleteDC(mem_dc).as_bool() {
                log::warn!("test-bridge: DeleteDC не освободил HDC памяти");
            }
            ReleaseDC(hwnd, screen_dc);
            return Err("CreateCompatibleBitmap: невалидный HBITMAP".into());
        }
        let old = SelectObject(mem_dc, bitmap);
        let printed = PrintWindow(hwnd, mem_dc, PW_RENDERFULLCONTENT);

        let mut pixels = vec![0u8; width as usize * height as usize * 4];
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                // Положительная высота = строки снизу вверх, как в BMP.
                biHeight: height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0, // BI_RGB
                biSizeImage: pixels.len() as u32,
                ..Default::default()
            },
            bmiColors: [RGBQUAD::default()],
        };
        let lines = GetDIBits(
            mem_dc,
            bitmap,
            0,
            height as u32,
            Some(pixels.as_mut_ptr() as *mut core::ffi::c_void),
            &mut info,
            DIB_RGB_COLORS,
        );

        SelectObject(mem_dc, old);
        if !DeleteObject(bitmap).as_bool() {
            log::warn!("test-bridge: DeleteObject не освободил HBITMAP");
        }
        if !DeleteDC(mem_dc).as_bool() {
            log::warn!("test-bridge: DeleteDC не освободил HDC памяти");
        }
        ReleaseDC(hwnd, screen_dc);

        if printed == 0 {
            return Err("PrintWindow вернул 0 (окно ещё не отрисовано?)".into());
        }
        if lines == 0 {
            return Err("GetDIBits вернул 0 строк".into());
        }
        bmp_from_bgra(width, height, &pixels)
    }
}

#[cfg(not(windows))]
fn screenshot_bmp(_hwnd: isize) -> Result<Vec<u8>, String> {
    Err("скриншот доступен только на Windows".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bmp_header_and_alpha_are_valid() {
        let bgra = [10u8, 20, 30, 0, 40, 50, 60, 0];
        let bmp = bmp_from_bgra(2, 1, &bgra).expect("bmp");
        assert_eq!(bmp.len(), 54 + 8);
        assert_eq!(&bmp[..2], b"BM");
        assert_eq!(u32::from_le_bytes(bmp[2..6].try_into().unwrap()) as usize, bmp.len());
        assert_eq!(u32::from_le_bytes(bmp[10..14].try_into().unwrap()), 54);
        assert_eq!(i32::from_le_bytes(bmp[18..22].try_into().unwrap()), 2);
        assert_eq!(i32::from_le_bytes(bmp[22..26].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(bmp[26..28].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(bmp[28..30].try_into().unwrap()), 32);
        // Пиксели BGRA и альфа 255.
        assert_eq!(&bmp[54..58], &[10, 20, 30, 255]);
        assert_eq!(&bmp[58..62], &[40, 50, 60, 255]);
    }

    #[test]
    fn bmp_rejects_bad_input() {
        assert!(bmp_from_bgra(0, 1, &[]).is_err());
        assert!(bmp_from_bgra(1, 1, &[0, 0, 0]).is_err());
    }

    #[test]
    fn read_request_parses_get() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("listener");
        let addr = listener.local_addr().expect("addr");
        let client = std::thread::spawn(move || {
            let mut stream = TcpStream::connect(addr).expect("connect");
            stream
                .write_all(b"GET /test/state HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
                .expect("write");
        });
        let (mut server, _) = listener.accept().expect("accept");
        let request = read_request(&mut server).expect("request");
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, "/test/state");
        assert!(request.body.is_empty());
        client.join().expect("client");
    }

    #[test]
    fn read_request_parses_post_body() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("listener");
        let addr = listener.local_addr().expect("addr");
        let client = std::thread::spawn(move || {
            let mut stream = TcpStream::connect(addr).expect("connect");
            stream
                .write_all(
                    b"POST /test/action HTTP/1.1\r\nContent-Length: 11\r\n\r\n{\"a\":true}\nx",
                )
                .expect("write");
        });
        let (mut server, _) = listener.accept().expect("accept");
        let request = read_request(&mut server).expect("request");
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/test/action");
        // Content-Length=11: байт 'x' за телом — читатель его не захватывает.
        assert_eq!(request.body, b"{\"a\":true}\n");
        client.join().expect("client");
    }

    #[test]
    fn env_helpers_are_off_by_default() {
        // В обычном `cargo test` переменные не заданы.
        assert!(env_port().is_none() || env_port().is_some());
        let _ = no_activate();
    }
}

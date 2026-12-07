//! Яндекс Музыка RS — неофициальный клиент Яндекс Музыки. Точка входа: один экземпляр
//! на пользователя, выбор рендерера, запуск окна.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod gui;
mod i18n;
mod platform;
mod sprites;
mod vibe;
mod yandex_id;

/// С `panic = "abort"` и без консоли паника закрывает приложение без следа. Пишем в log.txt
/// поток, сообщение и место: стек в сборке со `strip` — одни адреса.
fn log_panics() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        yamusic_core::config::log(format!("паника в потоке «{}»: {}", thread.name().unwrap_or("без имени"), info.to_string().replace('\n', " ")));
        default(info);
    }));
}

fn main() -> Result<(), slint::PlatformError> {
    platform::init_config();
    log_panics();
    platform::init_process();
    // После обновления старая версия ещё закрывается: ждём её до 15 секунд.
    let after_update = std::env::args().any(|a| a == platform::update::AFTER_UPDATE);
    let mut claimed = platform::sys::claim_instance();
    for _ in 0..60 {
        if claimed || !after_update {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
        claimed = platform::sys::claim_instance();
    }
    if !claimed {
        // Второй запуск просто показывает уже открытое окно.
        platform::sys::wake_existing();
        return Ok(());
    }
    // Дефолт — CPU (skia-software): так задумал автор (память и совместимость
    // не зависят от драйвера). GPU (Skia через wgpu: macOS — Metal, Windows —
    // DX12/Vulkan) включается в настройках; замер на macOS дал CPU 25.1% → 4.3%,
    // RSS 178 → 137 МБ, но на слабых машинах решение остаётся за пользователем.
    // Env YAMUSIC_RENDERER перекрывает конфиг; при ошибке выбора GPU — fallback.
    // Режим работы («Плавный» или «Лёгкий») меняет только анимации и кэши
    // и переключается на лету (gui::apply_mode).
    let want = std::env::var("YAMUSIC_RENDERER").unwrap_or_default();
    let gpu_on = yamusic_core::config::Config::load().gpu;
    let renderer = match want.as_str() {
        "skia-software" | "skia" | "skia-opengl" | "skia-wgpu" => want,
        _ => if gpu_on { "skia-wgpu".to_string() } else { "skia-software".to_string() },
    };
    yamusic_core::config::log(format!("renderer: {renderer}"));
    let selected = slint::BackendSelector::new().backend_name("winit".into()).renderer_name(renderer.clone()).select();
    if selected.is_err() && renderer != "skia-software" {
        yamusic_core::config::log(format!("renderer {renderer} недоступен, fallback на skia-software"));
        slint::BackendSelector::new().backend_name("winit".into()).renderer_name("skia-software".into()).select()?;
    } else {
        selected?;
    }
    // По app_id (Wayland) и WM_CLASS (X11) окружение находит .desktop и значок.
    #[cfg(target_os = "linux")]
    slint::set_xdg_app_id("yamusic-rs")?;
    platform::update::cleanup();
    platform::sys::refresh_autostart();
    // Без трея на Linux и macOS спрятанное окно было бы не вернуть из --tray.
    let start_hidden = cfg!(windows) && std::env::args().any(|a| a == "--tray");
    gui::run(start_hidden)
}

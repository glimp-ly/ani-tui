// ============================================================
// src/main.rs — Punto de entrada de ani-tui
// ============================================================
//
// Inicializa la terminal, lanza el event loop de la TUI y
// restaura el estado del terminal al salir.
//
// Subcomandos disponibles:
//   ani-tui          → Lanza la TUI interactiva (modo por defecto)
//   ani-tui search   → Búsqueda simple sin TUI (salida texto)
//   ani-tui serve    → API REST en modo servidor (puerto 3030)
// ============================================================

mod app;
mod discord;
mod config;
mod cover;
mod logger;
mod player;
mod resolver;
mod scraper;
mod security;
mod storage;
mod structs;
mod ui;

#[cfg(feature = "serve")]
mod routes;

use anyhow::Result;
use clap::{Parser, Subcommand};
use crossterm::event::{KeyCode, KeyModifiers};
use tokio::sync::mpsc::UnboundedSender;

use app::{App, Screen};
use structs::AudioType;

// ————————————————————————————————————————————————
// CLI con Clap
// ————————————————————————————————————————————————

/// ani-tui — Busca y reproduce anime desde la terminal, sin anuncios
#[derive(Parser, Debug)]
#[command(
    name = "ani-tui",
    version = "0.2.0",
    author = "glimp",
    about = "🎌 TUI para buscar y reproducir anime sin anuncios",
    long_about = None
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Lanza la interfaz TUI interactiva (modo por defecto)
    Tui,

    /// Busca anime sin abrir la TUI (salida en texto plano)
    Search {
        /// Nombre del anime a buscar
        query: String,

        /// Página de resultados (por defecto: 1)
        #[arg(short, long, default_value_t = 1)]
        page: u32,
    },

    /// Levanta la API REST en el puerto 3030 (modo legacy)
    #[cfg(feature = "serve")]
    Serve {
        /// Puerto del servidor (por defecto: 3030)
        #[arg(short, long, default_value_t = config::SERVE_PORT)]
        port: u16,
    },
}

// ————————————————————————————————————————————————
// Entry point
// ————————————————————————————————————————————————

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    // Asegura siempre la existencia de ~/.config/ani-tui/ al iniciar la aplicación
    let _ = storage::ensure_config_dir();

    // — Inicializar logger global al arrancar (aplica a todos los subcomandos) —
    if let Some(log_path) = logger::get_log_path() {
        // Solo mostrar la ruta si estamos en modo verbose/debug
        // En modo normal, el log es silencioso para no contaminar la salida
        let _ = log_path; // silenciar warning de unused
    }

    match cli.command {
        // Sin subcomando → TUI interactiva
        None | Some(Commands::Tui) => {
            run_tui().await?;
        }

        // Subcomando search → búsqueda en texto plano
        Some(Commands::Search { query, page }) => {
            run_search_plain(&query, page).await?;
        }

        // Subcomando serve → API REST
        #[cfg(feature = "serve")]
        Some(Commands::Serve { port }) => {
            run_serve(port).await?;
        }
    }

    Ok(())
}

// ————————————————————————————————————————————————
// Modo TUI
// ————————————————————————————————————————————————

/// Lanza la TUI interactiva con Ratatui + Crossterm.
async fn run_tui() -> Result<()> {
    use crossterm::{
        execute,
        terminal::{
            disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
        },
        event::{self, Event, KeyEventKind},
    };
    use ratatui::{backend::CrosstermBackend, Terminal};
    use std::io;
    use std::time::Duration;
    use tokio::sync::mpsc;

    // — Inicializar logger (primero de todo) —
    // El logger registra todos los eventos internos a ~/.local/share/ani-tui/logs/
    if let Some(log_path) = logger::get_log_path() {
        eprintln!("[ani-tui] Logs en: {}", log_path.display());
    }

    // — Configurar terminal —
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;

    // Consultar protocolo gráfico tras entrar en alternate screen y antes de leer eventos
    let picker = cover::detect_picker();

    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    // — Canal para resultados asíncronos —
    // Los scrapers corren en tareas Tokio separadas y envían resultados
    // de vuelta al event loop mediante este canal.
    let (tx, mut rx) = mpsc::unbounded_channel::<AppEvent>();

    // — Worker en background para redimensionado/codificación de portadas —
    let (resize_tx, mut resize_rx) =
        mpsc::unbounded_channel::<ratatui_image::thread::ResizeRequest>();
    let tx_resize = tx.clone();
    tokio::spawn(async move {
        while let Some(req) = resize_rx.recv().await {
            match tokio::task::spawn_blocking(move || req.resize_encode()).await {
                Ok(Ok(completed)) => {
                    let _ = tx_resize.send(AppEvent::CoverResized(completed));
                }
                Ok(Err(e)) => {
                    logger::log_warn("cover", &format!("error codificando portada: {}", e));
                }
                Err(e) => {
                    logger::log_warn("cover", &format!("worker de portada abortado: {}", e));
                }
            }
        }
    });

    // — Worker en background para recibir progreso de reproducción desde mpv —
    let (progress_tx, mut progress_rx) = mpsc::unbounded_channel::<player::ProgressUpdate>();
    let tx_progress = tx.clone();
    tokio::spawn(async move {
        while let Some(update) = progress_rx.recv().await {
            let _ = tx_progress.send(AppEvent::PlaybackProgress(update));
        }
    });

    // — Cargar configuración e historial de ~/.config/ani-tui/ —
    let (config_dir, user_config, history) = storage::init_and_load();

    let discord_rpc = if user_config.discord_rpc_enabled {
        match std::env::var("ANI_TUI_DISCORD_APP_ID") {
            Ok(app_id) if !app_id.trim().is_empty() => Some(discord::DiscordRpc::start(app_id)),
            _ => {
                logger::log_warn("discord", "RPC desactivado: falta ANI_TUI_DISCORD_APP_ID");
                None
            }
        }
    } else {
        None
    };

    // — Inicializar estado de la aplicación —
    let mut app = App::new();
    app.init_storage(config_dir, user_config, history);
    app.init_cover_worker(picker, resize_tx);

    // — Pantalla anterior para el overlay de ayuda —
    let mut prev_screen = Screen::Search;

    // ————————————————————————————————
    // Event loop principal
    // ————————————————————————————————
    loop {
        // — Procesar mensajes de tareas asíncronas antes de renderizar —
        while let Ok(event) = rx.try_recv() {
            handle_app_event(&mut app, event, discord_rpc.as_ref());
        }

        // — Disparar descarga de portada pendiente tras debounce —
        if let Some(url) = app.take_due_cover_fetch() {
            spawn_cover_fetch(&tx, url);
        }

        // — Renderizar UI —
        terminal.draw(|f| ui::render(f, &mut app))?;

        // — Procesar evento de input (poll corto mientras haya carga/portada pendiente) —
        let poll_ms = if app.loading.is_loading() || app.has_pending_cover_work() {
            20
        } else {
            100
        };
        if event::poll(Duration::from_millis(poll_ms))? {
            if let Event::Key(key) = event::read()? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }

                // Limpiar error/info al presionar cualquier tecla
                if app.error_message.is_some() {
                    app.error_message = None;
                    continue;
                }
                if app.info_message.is_some() {
                    app.info_message = None;
                    continue;
                }

                // No procesar input mientras carga
                if app.loading.is_loading() {
                    continue;
                }

                // — Manejar input según pantalla activa —
                match app.screen {
                    Screen::Search => handle_search_input(
                        &mut app, key.code, key.modifiers, &tx
                    ).await,

                    Screen::Results => handle_results_input(
                        &mut app, key.code, key.modifiers, &tx
                    ).await,

                    Screen::Episodes => handle_episodes_input(
                        &mut app, key.code, &tx
                    ).await,

                    Screen::Sources => handle_sources_input(
                        &mut app, key.code, &tx, &progress_tx
                    ),

                    Screen::Help => {
                        // Cualquier tecla cierra el modal de ayuda
                        app.screen = prev_screen.clone();
                        app.sync_cover_selection(true);
                    }
                }

                // Abrir ayuda con '?'
                if key.code == KeyCode::Char('?') && app.screen != Screen::Help {
                    prev_screen = app.screen.clone();
                    app.screen = Screen::Help;
                }
            }
        } else {
            // Timeout → avanzar animación del spinner si hay carga o portada descargándose
            if app.loading.is_loading() || app.has_pending_cover_work() {
                app.tick_spinner();
            }
        }

        if app.should_quit {
            break;
        }
    }

    // — Restaurar terminal —
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;

    Ok(())
}

// ————————————————————————————————————————————————
// Eventos de tareas asíncronas → App
// ————————————————————————————————————————————————

/// Eventos que las tareas asíncronas envían al event loop principal.
enum AppEvent {
    DiscordUpdate {
        title: String,
        episode: u32,
        cover_url: Option<String>,
    },
    /// Resultados de búsqueda recibidos
    SearchResults {
        animes: Vec<structs::Anime>,
        page: u32,
        total_pages: u32,
        query: String,
    },
    /// Episodios de un anime cargados
    EpisodesLoaded {
        anime: structs::Anime,
        episodes: Vec<structs::Episode>,
    },
    /// Fuentes de video cargadas
    SourcesLoaded {
        episode: structs::Episode,
        sources: structs::EpisodeSources,
    },
    /// Resultado de lanzar reproducción en mpv o navegador
    PlayFinished(player::PlayResult),
    /// Progreso reportado en vivo por `mpv` mediante IPC
    PlaybackProgress(player::ProgressUpdate),
    /// Portada descargada y decodificada (None si falló)
    CoverLoaded {
        url: String,
        image: Option<image::DynamicImage>,
    },
    /// Portada redimensionada y codificada para el protocolo de terminal
    CoverResized(ratatui_image::thread::ResizeResponse),
    /// Error en una operación asíncrona
    Error(String),
}

/// Descarga y decodifica una portada en background sin bloquear la TUI.
fn spawn_cover_fetch(tx: &UnboundedSender<AppEvent>, url: String) {
    let tx = tx.clone();
    tokio::spawn(async move {
        let image = match cover::fetch_cover(&url).await {
            Ok(img) => Some(img),
            Err(e) => {
                logger::log_warn("cover", &format!("no se pudo cargar portada {}: {}", url, e));
                None
            }
        };
        let _ = tx.send(AppEvent::CoverLoaded { url, image });
    });
}

/// Procesa un evento de tarea asíncrona y actualiza el estado de la app.
fn handle_app_event(app: &mut App, event: AppEvent, discord_rpc: Option<&discord::DiscordRpc>) {
    match event {
        AppEvent::DiscordUpdate { title, episode, cover_url } => {
            if let Some(rpc) = discord_rpc {
                rpc.update(title, episode, cover_url);
            }
        }
        AppEvent::SearchResults { animes, page, total_pages, query } => {
            if animes.is_empty() {
                app.set_error(format!("No se encontraron resultados para \"{}\"", query));
            } else {
                app.set_search_results(animes, page, total_pages, query);
            }
        }
        AppEvent::EpisodesLoaded { anime, episodes } => {
            if episodes.is_empty() {
                app.set_error("No se encontraron episodios para este anime".to_string());
            } else {
                app.set_episodes(anime, episodes);
            }
        }
        AppEvent::SourcesLoaded { episode, sources } => {
            app.set_sources(episode, sources);
        }
        AppEvent::PlayFinished(result) => {
            app.loading = app::LoadingState::Idle;
            match result {
                player::PlayResult::LaunchedMpv { ref url, .. } => {
                    logger::log_info(
                        "tui",
                        &format!("mpv lanzado: {}", structs::truncate_chars(url, 50)),
                    );
                    app.set_info(result.display_message());
                }
                player::PlayResult::LaunchedBrowser { ref url } => {
                    logger::log_info(
                        "tui",
                        &format!("Navegador abierto: {}", structs::truncate_chars(url, 50)),
                    );
                    app.set_info(result.display_message());
                }
                player::PlayResult::NoSources => {
                    app.set_error("No hay fuentes disponibles para este audio".to_string());
                }
                player::PlayResult::Error(ref e) => {
                    app.set_error(format!("Error al reproducir: {}", e));
                }
            }
        }
        AppEvent::PlaybackProgress(update) => {
            app.apply_playback_progress(update);
        }
        AppEvent::CoverLoaded { url, image } => {
            app.handle_cover_loaded(url, image);
        }
        AppEvent::CoverResized(completed) => {
            app.handle_cover_resized(completed);
        }
        AppEvent::Error(msg) => {
            app.set_error(msg);
        }
    }
}

// ————————————————————————————————————————————————
// Manejadores de input por pantalla
// ————————————————————————————————————————————————

/// Maneja el input de teclado en la pantalla de búsqueda.
async fn handle_search_input(
    app: &mut App,
    code: KeyCode,
    modifiers: KeyModifiers,
    tx: &UnboundedSender<AppEvent>,
) {
    if app.search_focus == app::SearchFocus::History {
        match code {
            KeyCode::Esc | KeyCode::Tab | KeyCode::BackTab | KeyCode::Char('/') => {
                app.search_focus = app::SearchFocus::Input;
            }
            KeyCode::Up | KeyCode::Char('k') => app.list_up(),
            KeyCode::Down | KeyCode::Char('j') => app.list_down(),
            KeyCode::Char('d') | KeyCode::Delete => app.remove_selected_history(),
            KeyCode::Char('q') if app.search_input.is_empty() => {
                app.should_quit = true;
            }
            KeyCode::Enter => {
                if let Some(anime) = app.selected_history_anime() {
                    trigger_load_episodes(app, tx, anime).await;
                }
            }
            _ => {}
        }
        return;
    }

    match code {
        // Salir
        KeyCode::Esc | KeyCode::Char('q') if app.search_input.is_empty() => {
            app.should_quit = true;
        }
        // Cambiar foco al historial reciente
        KeyCode::Tab | KeyCode::BackTab | KeyCode::Down if !app.history.animes.is_empty() => {
            app.toggle_search_focus();
        }
        // Borrar campo completo con Ctrl+U
        KeyCode::Char('u') if modifiers.contains(KeyModifiers::CONTROL) => {
            app.search_input.clear();
            app.cursor_position = 0;
        }
        // Borrar carácter
        KeyCode::Backspace => app.delete_char(),
        // Inicio/fin del campo
        KeyCode::Home => app.cursor_home(),
        KeyCode::End => app.cursor_end(),
        // Buscar
        KeyCode::Enter => {
            let query = app.search_input.trim().to_string();
            if !query.is_empty() {
                trigger_search(app, tx, query, 1).await;
            }
        }
        // Input de texto
        KeyCode::Char(c) => app.input_char(c),
        _ => {}
    }
}

/// Inicia una búsqueda asíncrona y envía resultados al channel.
async fn trigger_search(
    app: &mut App,
    tx: &UnboundedSender<AppEvent>,
    query: String,
    page: u32,
) {
    app.loading = app::LoadingState::SearchingAnime;
    let tx = tx.clone();
    let q = query.clone();

    tokio::spawn(async move {
        match scraper::search_anime(&q, page).await {
            Ok(result) => {
                let _ = tx.send(AppEvent::SearchResults {
                    animes: result.animes,
                    page: result.pagination.current_page,
                    total_pages: result.pagination.total_pages,
                    query: q,
                });
            }
            Err(e) => {
                let _ = tx.send(AppEvent::Error(format!("Error al buscar: {}", e)));
            }
        }
    });
}

/// Maneja el input de teclado en la pantalla de resultados.
async fn handle_results_input(
    app: &mut App,
    code: KeyCode,
    _modifiers: KeyModifiers,
    tx: &UnboundedSender<AppEvent>,
) {
    match code {
        KeyCode::Esc => app.go_back(),
        KeyCode::Up | KeyCode::Char('k') => app.list_up(),
        KeyCode::Down | KeyCode::Char('j') => app.list_down(),
        // Ir a pantalla de búsqueda con '/'
        KeyCode::Char('/') => {
            app.screen = app::Screen::Search;
            app.sync_cover_selection(true);
        }
        // Página siguiente
        KeyCode::Right if app.results_page < app.results_total_pages => {
            if let Some(ref query) = app.last_query.clone() {
                trigger_search(app, tx, query.clone(), app.results_page + 1).await;
            }
        }
        // Página anterior
        KeyCode::Left if app.results_page > 1 => {
            if let Some(ref query) = app.last_query.clone() {
                trigger_search(app, tx, query.clone(), app.results_page - 1).await;
            }
        }
        // Seleccionar anime y cargar episodios
        KeyCode::Enter => {
            if let Some(idx) = app.results_state.selected() {
                if let Some(anime) = app.search_results.get(idx).cloned() {
                    trigger_load_episodes(app, tx, anime).await;
                }
            }
        }
        _ => {}
    }
}

/// Inicia la carga asíncrona de episodios para un anime.
async fn trigger_load_episodes(
    app: &mut App,
    tx: &UnboundedSender<AppEvent>,
    anime: structs::Anime,
) {
    app.loading = app::LoadingState::LoadingEpisodes;
    let tx = tx.clone();

    tokio::spawn(async move {
        let mut a = anime.clone();
        match scraper::get_episodes(&mut a).await {
            Ok(episodes) => {
                let _ = tx.send(AppEvent::EpisodesLoaded { anime: a, episodes });
            }
            Err(e) => {
                let _ = tx.send(AppEvent::Error(format!("Error al cargar episodios: {}", e)));
            }
        }
    });
}

/// Maneja el input de teclado en la pantalla de episodios.
async fn handle_episodes_input(
    app: &mut App,
    code: KeyCode,
    tx: &UnboundedSender<AppEvent>,
) {
    let page_size = 10usize;

    match code {
        KeyCode::Esc => app.go_back(),
        KeyCode::Up | KeyCode::Char('k') => app.list_up(),
        KeyCode::Down | KeyCode::Char('j') => app.list_down(),
        // Saltar página arriba/abajo
        KeyCode::PageUp => {
            for _ in 0..page_size { app.list_up(); }
        }
        KeyCode::PageDown => {
            for _ in 0..page_size { app.list_down(); }
        }
        // Ir al inicio/fin
        KeyCode::Home => {
            if !app.episodes.is_empty() {
                app.episodes_state.select(Some(0));
            }
        }
        KeyCode::End => {
            let len = app.episodes.len();
            if len > 0 {
                app.episodes_state.select(Some(len - 1));
            }
        }
        // Cargar fuentes del episodio seleccionado
        KeyCode::Enter => {
            if let Some(idx) = app.episodes_state.selected() {
                if let Some(episode) = app.episodes.get(idx).cloned() {
                    trigger_load_sources(app, tx, episode).await;
                }
            }
        }
        _ => {}
    }
}

/// Inicia la carga asíncrona de fuentes de video para un episodio.
async fn trigger_load_sources(
    app: &mut App,
    tx: &UnboundedSender<AppEvent>,
    episode: structs::Episode,
) {
    app.loading = app::LoadingState::LoadingSources;
    let tx = tx.clone();

    tokio::spawn(async move {
        let ep = episode.clone();
        match scraper::get_video_sources(&ep.anime_slug, ep.number).await {
            Ok(sources) => {
                let _ = tx.send(AppEvent::SourcesLoaded { episode: ep, sources });
            }
            Err(e) => {
                let _ = tx.send(AppEvent::Error(format!("Error al cargar fuentes: {}", e)));
            }
        }
    });
}

/// Maneja el input de teclado en la pantalla de fuentes de video.
fn handle_sources_input(
    app: &mut App,
    code: KeyCode,
    tx: &UnboundedSender<AppEvent>,
    progress_tx: &UnboundedSender<player::ProgressUpdate>,
) {
    match code {
        KeyCode::Esc => app.go_back(),
        KeyCode::Up | KeyCode::Char('k') => app.list_up(),
        KeyCode::Down | KeyCode::Char('j') => app.list_down(),
        // Cambiar entre SUB y DUB
        KeyCode::Tab | KeyCode::BackTab => {
            if app.sources.has_dub() {
                app.toggle_audio();
            }
        }
        KeyCode::Char('s') => {
            if app.selected_audio != AudioType::Sub {
                app.toggle_audio();
            }
        }
        KeyCode::Char('d') => {
            if app.sources.has_dub() && app.selected_audio != AudioType::Dub {
                app.toggle_audio();
            }
        }
        // Reproducir desde el minuto guardado (Enter) o desde 00:00 (r)
        KeyCode::Enter => launch_selected_source(app, tx, progress_tx, true),
        KeyCode::Char('r') => launch_selected_source(app, tx, progress_tx, false),
        _ => {}
    }
}

fn launch_selected_source(
    app: &mut App,
    tx: &UnboundedSender<AppEvent>,
    progress_tx: &UnboundedSender<player::ProgressUpdate>,
    resume: bool,
) {
    let sources = app.sources.get(&app.selected_audio);
    if sources.is_empty() {
        let _ = tx.send(AppEvent::PlayFinished(player::PlayResult::NoSources));
        return;
    }

    let Some(idx) = app.sources_state.selected() else {
        return;
    };
    let Some(source) = sources.get(idx).cloned() else {
        return;
    };

    let start_secs = if resume {
        app.selected_episode_resume_secs()
    } else {
        None
    };

    let (anime_slug, episode_number, anime_title, cover_url) = match (&app.selected_anime, &app.selected_episode) {
        (Some(anime), Some(ep)) => (anime.slug.clone(), ep.number, anime.title.clone(), anime.cover_url.clone()),
        _ => return,
    };

    app.record_current_launch();
    app.loading = app::LoadingState::LaunchingPlayer;

    let tx = tx.clone();
    let options = player::PlayOptions {
        anime_slug,
        episode_number,
        start_secs,
        progress_tx: Some(progress_tx.clone()),
    };

    tokio::spawn(async move {
        let result = player::play_source_async(&source, options).await;

        if matches!(
            &result,
            player::PlayResult::LaunchedMpv { .. } | player::PlayResult::LaunchedBrowser { .. }
        ) {
            let _ = tx.send(AppEvent::DiscordUpdate {
                title: anime_title,
                episode: episode_number,
                cover_url,
            });
        }

        let _ = tx.send(AppEvent::PlayFinished(result));
    });
}

// ————————————————————————————————————————————————
// Modo búsqueda simple (sin TUI)
// ————————————————————————————————————————————————

/// Ejecuta una búsqueda y muestra los resultados en texto plano.
/// Útil para scripting o uso en pipelines de shell.
async fn run_search_plain(query: &str, page: u32) -> Result<()> {
    println!("🔍 Buscando \"{}\" (página {})...", query, page);

    match scraper::search_anime(query, page).await {
        Ok(result) => {
            println!(
                "📋 {} resultados (página {}/{}):\n",
                result.pagination.total_records,
                result.pagination.current_page,
                result.pagination.total_pages
            );
            for (i, anime) in result.animes.iter().enumerate() {
                println!(
                    "  {:2}. [{}] {}",
                    i + 1,
                    anime.category.display(),
                    anime.title
                );
                println!("      URL: {}", anime.page_url(config::BASE_URL));
                if let Some(ref cover) = anime.cover_url {
                    println!("      Portada: {}", cover);
                }
                if !anime.synopsis.is_empty() {
                    // Mostrar primer párrafo de la sinopsis
                    let first_line = anime.synopsis.lines().next().unwrap_or("");
                    let truncated_slice = structs::truncate_chars(first_line, 80);
                    let truncated = if truncated_slice.len() < first_line.len() {
                        format!("{}...", truncated_slice)
                    } else {
                        first_line.to_string()
                    };
                    println!("      {}", truncated);
                }
                println!();
            }
        }
        Err(e) => {
            eprintln!("❌ Error al buscar: {}", e);
            std::process::exit(1);
        }
    }

    Ok(())
}

// ————————————————————————————————————————————————
// Modo API REST (subcomando serve)
// ————————————————————————————————————————————————

#[cfg(feature = "serve")]
async fn run_serve(port: u16) -> Result<()> {
    use std::net::SocketAddr;
    use tokio::net::TcpListener;
    use tower_http::cors::{CorsLayer, Any};

    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    let app = routes::create_routes().layer(cors);

    let ip: std::net::IpAddr = config::SERVE_ADDR.parse()?;
    let addr = SocketAddr::new(ip, port);
    let listener = TcpListener::bind(addr).await?;
    println!("🚀 API REST iniciada en http://{}", addr);
    println!("   Endpoints:");
    println!("   GET /search?q=<query>              — buscar anime");
    println!("   GET /anime/<slug>/episodes          — listar episodios");
    println!("   GET /episode/<slug>/<number>/sources — fuentes de video");

    axum::serve(listener, app).await?;
    Ok(())
}
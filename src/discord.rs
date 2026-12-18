use discord_rich_presence::{activity, DiscordIpc, DiscordIpcClient};
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};

fn discord_cover_url(url: &str) -> String {
    let encoded: String = url
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{:02X}", b)
            }
        })
        .collect();

    format!(
        "https://wsrv.nl/?url={}&w=309&h=309&fit=contain&output=png&transparency=true",
        encoded
    )
}

enum Command {
    Update {
        title: String,
        episode: u32,
        cover_url: Option<String>,
    },
    Shutdown,
}

pub struct DiscordRpc {
    tx: Sender<Command>,
    worker: Option<JoinHandle<()>>,
}

impl DiscordRpc {
    pub fn start(app_id: String) -> Self {
        let (tx, rx) = mpsc::channel();

        let worker = thread::spawn(move || {
            let mut client: Option<DiscordIpcClient> = None;

            while let Ok(command) = rx.recv() {
                match command {
                    Command::Update {
                        title,
                        episode,
                        cover_url,
                    } => {
                        if client.is_none() {
                            let mut new_client = DiscordIpcClient::new(&app_id);
                            match new_client.connect() {
                                Ok(()) => client = Some(new_client),
                                Err(error) => {
                                    crate::logger::log_warn(
                                        "discord",
                                        &format!("No se pudo conectar: {error}"),
                                    );
                                }
                            }
                        }

                        let mut failed = false;

                        if let Some(active_client) = client.as_mut() {
                            let mut presence = activity::Activity::new()
                                .name(title.clone())
                                .details(format!("Episodio {episode}"))
                                .activity_type(activity::ActivityType::Watching);

                            if let Some(url) = cover_url {
                                presence = presence.assets(
                                    activity::Assets::new()
                                        .large_image(discord_cover_url(&url))
                                        .large_text(title),
                                );
                            }

                            if let Err(error) = active_client.set_activity(presence) {
                                crate::logger::log_warn(
                                    "discord",
                                    &format!("Error al actualizar: {error}"),
                                );
                                let _ = active_client.close();
                                failed = true;
                            }
                        }

                        if failed {
                            client = None;
                        }
                    }
                    Command::Shutdown => {
                        if let Some(mut active_client) = client {
                            let _ = active_client.clear_activity();
                            let _ = active_client.close();
                        }
                        break;
                    }
                }
            }
        });

        Self {
            tx,
            worker: Some(worker),
        }
    }

    pub fn update(&self, title: String, episode: u32, cover_url: Option<String>) {
        let _ = self.tx.send(Command::Update {
            title,
            episode,
            cover_url,
        });
    }
}

impl Drop for DiscordRpc {
    fn drop(&mut self) {
        let _ = self.tx.send(Command::Shutdown);

        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

//! The connection form: one layout that reshapes per driver. Sockets and SSL
//! for PostgreSQL, MySQL, MariaDB and ClickHouse, a file and two pragmas for SQLite; the
//! environment tags follow either one, so they read the same for every driver.

use std::path::Path;
use std::time::Duration;

use egui::{
    Align, Atom, ComboBox, Frame, Id, Label, Layout, Margin, Panel, Rect, RichText, Role, ScrollArea, Stroke,
    StrokeKind, TextEdit, TextStyle, Ui, WidgetInfo, pos2, vec2,
};

use super::{ConnectApp, Link};
use crate::model::{
    Draft, Driver, Environment, Field, HttpTls, MyTls, PgSsl, abbreviate_home, expand_home,
    is_clickhouse_cloud,
};
use crate::theme::{Palette, sans, semibold};
use crate::widgets::{self, Icon, InputOpts, Kind};

const GAP: f32 = 10.0;

/// How long a server that's awake takes to answer at most. ClickHouse Cloud puts one that isn't
/// used to sleep, and holds the next question until it's up.
const QUICK: Duration = Duration::from_secs(3);

/// The width of each of two fields side by side in `width`: every pair on
/// the form splits evenly, so their second fields line up (2026-11-13; Host
/// and Port were two-thirds and a third before).
fn half_of(width: f32) -> f32 {
    ((width - GAP) / 2.0).max(80.0)
}

fn grid_row(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = GAP;
        add(ui);
    });
}

/// A file from the system's dialog, opening where `current` is or else at
/// `otherwise`, written with `~` where it can be.
fn picked_file(title: &str, current: &str, otherwise: Option<&str>) -> Option<String> {
    let mut dialog = rfd::FileDialog::new().set_title(title);
    let beside = expand_home(current.trim()).parent().map(Path::to_path_buf);
    let start = beside.filter(|dir| dir.is_dir()).or_else(|| otherwise.map(expand_home));
    if let Some(dir) = start.filter(|dir| dir.is_dir()) {
        dialog = dialog.set_directory(dir);
    }
    dialog.pick_file().map(|picked| abbreviate_home(&picked.to_string_lossy()))
}

/// A labelled cell: caption on top, the control below, `width` wide.
fn field<R>(ui: &mut Ui, p: &Palette, width: f32, label: &str, add: impl FnOnce(&mut Ui, Id) -> R) -> R {
    ui.allocate_ui_with_layout(vec2(width, 0.0), Layout::top_down(Align::Min), |ui| {
        ui.set_width(width);
        ui.spacing_mut().item_spacing.y = 4.0;
        let label = widgets::field_label(ui, p, label);
        add(ui, label.id)
    })
    .inner
}

/// The database, as a dropdown with each one's mark (proposal 14). Returns
/// whether another was picked.
fn driver_picker(ui: &mut Ui, p: &Palette, driver: &mut Driver) -> bool {
    const MARK: f32 = 16.0;
    let mark = |d: Driver| {
        let (icon, color) = (widgets::driver_icon(d), p.muted);
        Atom::paint(vec2(MARK, MARK), move |ui, a| icon.paint(ui.painter(), a.rect.center(), color))
    };
    // As wide as the longest name needs, so the box keeps its width whichever is picked.
    let font = TextStyle::Button.resolve(ui.style());
    let text = Driver::ALL
        .iter()
        .map(|d| ui.painter().layout_no_wrap(d.label().to_owned(), font.clone(), p.fg).size().x)
        .fold(0.0, f32::max);
    let s = ui.spacing();
    let width = s.button_padding.x * 2.0 + MARK + s.icon_spacing * 2.0 + text + s.icon_width;

    let before = *driver;
    let response = ComboBox::from_id_salt("driver")
        .icon(widgets::dropdown_chevron(p.muted))
        .width(width.ceil())
        .selected_text((mark(before), before.label()))
        .show_ui(ui, |ui| {
            for d in Driver::ALL {
                ui.selectable_value(driver, d, (mark(d), d.label()));
            }
        })
        .response;
    response.widget_info(|| {
        let mut info = WidgetInfo::labeled(Role::ComboBox, true, "Driver");
        info.current_text_value = Some(before.label().to_owned());
        info
    });
    *driver != before
}

/// How the connection's encrypted, from those a database has: `named`, its label and its id.
fn tls_box<T: Copy + PartialEq>(
    ui: &mut Ui,
    p: &Palette,
    width: f32,
    named: (&str, &str),
    now: &mut T,
    modes: &[(T, &str)],
) {
    let shown = modes.iter().find(|(mode, _)| mode == now).map_or("", |(_, label)| *label);
    field(ui, p, width, named.0, |ui, l| {
        ComboBox::from_id_salt(named.1)
            .icon(widgets::dropdown_chevron(p.muted))
            .width(width)
            .selected_text(shown)
            .show_ui(ui, |ui| {
                for (mode, label) in modes {
                    ui.selectable_value(now, *mode, *label);
                }
            })
            .response
            .labelled_by(l)
    });
}

/// A line of words that ends in a link, both in the middle of it: as tall as the link, and not
/// as a button is.
fn words_and_link(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    ui.scope(|ui| {
        ui.spacing_mut().interact_size.y = 21.0;
        ui.horizontal_wrapped(add);
    });
}

/// Under a port that isn't the one to use, whose right one is a click away.
fn native_port_note(ui: &mut Ui, p: &Palette, d: &mut Draft) {
    words_and_link(ui, |ui| {
        ui.spacing_mut().item_spacing.x = 3.0;
        let color = p.env(Environment::Staging).0;
        ui.label(RichText::new("OttoSQL uses 8123, or 8443 with TLS.").font(sans(11.5)).color(color));
        let right = d.http_tls.port().to_string();
        if widgets::link(ui, p, &format!("Use {right}")) {
            d.port = right;
        }
    });
}

/// Under the TLS box, beside what causes it and what mends it (design/clickhouse.html, 2A). It's
/// a warning and no more: many companies' own servers are set up so (decided 2026-12-29).
fn open_password_note(ui: &mut Ui, p: &Palette, d: &mut Draft) {
    let colors = p.env(Environment::Staging);
    Frame::new().fill(colors.1).corner_radius(7).inner_margin(Margin::symmetric(11, 6)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        words_and_link(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let words = "Without TLS, your password can be read on its way to this server.";
            ui.label(RichText::new(words).font(sans(12.5)).color(colors.0));
            if widgets::link(ui, p, "Turn TLS on") {
                d.set_http_tls(HttpTls::On);
            }
        });
    });
}

fn text(label: Id, hint: &str, invalid: bool) -> InputOpts<'_> {
    InputOpts { hint, invalid, mono: false, labelled_by: Some(label), ..Default::default() }
}

impl ConnectApp {
    pub(super) fn form(&mut self, ui: &mut Ui, p: &Palette) {
        Panel::top("form-head")
            .resizable(false)
            .frame(Frame::new().fill(p.surface).inner_margin(Margin::symmetric(20, 12)))
            .show(ui, |ui| self.form_head(ui, p));
        Panel::bottom("form-foot")
            .resizable(false)
            .frame(Frame::new().fill(p.surface).inner_margin(Margin::symmetric(20, 12)))
            .show(ui, |ui| self.form_foot(ui, p));

        ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
            Frame::new().inner_margin(Margin::symmetric(20, 18)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                // The environment tag is a safety control, so it sits above the
                // SSH settings and never scrolls out of view behind them.
                if self.view.draft.driver.is_file() {
                    self.file_section(ui, p);
                } else {
                    self.server_section(ui, p);
                }
                ui.add_space(18.0);
                self.environment_section(ui, p);
                if !self.view.draft.driver.is_file() {
                    ui.add_space(18.0);
                    self.ssh_section(ui, p);
                }
            });
        });
    }

    fn form_head(&mut self, ui: &mut Ui, p: &Palette) {
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let mut driver = self.view.draft.driver;
                if driver_picker(ui, p, &mut driver) {
                    self.view.draft.set_driver(driver);
                    self.view.banner = None;
                    self.view.invalid = None;
                    self.view.testing = None;
                }
                ui.add_space(16.0);
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    let dirty = self.is_dirty() && self.view.selected.is_some();
                    let tag_room = if dirty { 70.0 } else { 0.0 };
                    let hint = self.view.draft.effective_name();
                    // Hug the text so the "unsaved" tag sits right after the name.
                    let shown = if self.view.draft.name.is_empty() { &hint } else { &self.view.draft.name };
                    let text_width =
                        ui.painter().layout_no_wrap(shown.clone(), semibold(15.0), p.fg).size().x + 16.0;
                    let width = text_width.clamp(120.0, (ui.available_width() - tag_room).max(120.0));
                    let name = TextEdit::singleline(&mut self.view.draft.name)
                        .font(semibold(15.0))
                        .frame(Frame::new().inner_margin(Margin::symmetric(2, 3)))
                        .desired_width(width)
                        .hint_text(RichText::new(hint).color(p.faint))
                        .show(ui);
                    let response = &name.response;
                    let underline = if response.has_focus() {
                        Some(p.accent)
                    } else if response.hovered() {
                        Some(p.border_strong)
                    } else {
                        None
                    };
                    if let Some(color) = underline {
                        let r = response.rect;
                        ui.painter().hline(r.x_range(), r.bottom(), Stroke::new(1.0, color));
                    }
                    if dirty {
                        // On the name's baseline, not centred beside it, which sits it low.
                        let font = sans(11.0);
                        let top = name.galley_pos.y + widgets::baseline(ui, semibold(15.0))
                            - widgets::baseline(ui, font.clone());
                        let size =
                            ui.painter().layout_no_wrap("unsaved".to_owned(), font.clone(), p.faint).size();
                        let at = Rect::from_min_size(pos2(ui.cursor().left(), top), size);
                        ui.put(at, Label::new(RichText::new("unsaved").font(font).color(p.faint)));
                    }
                });
            });
        });
    }

    fn server_section(&mut self, ui: &mut Ui, p: &Palette) {
        let invalid = self.view.invalid;
        let password_saved = self.password_saved();
        let where_kept = self.secrets.where_kept();
        self.section_heading(ui, p, "server");
        let host_id = self.host_id();
        let to_password = self.view.focus.take_if(|f| *f == Field::Password).is_some();
        let missing = self.view.filled.as_mut().map(|f| &mut f.missing_password);
        let d = &mut self.view.draft;
        ui.add_space(8.0);
        let (full, half) = (ui.available_width(), half_of(ui.available_width()));

        grid_row(ui, |ui| {
            field(ui, p, half, "Host", |ui, l| {
                let options = text(l, "localhost", invalid == Some(Field::Host));
                if widgets::input(ui, p, &mut d.host, InputOpts { id: Some(host_id), ..options }).changed() {
                    d.host_typed();
                }
            });
            field(ui, p, half, "Port", |ui, l| {
                let hint = d.usual_port(d.driver).map(|port| port.to_string()).unwrap_or_default();
                if widgets::input(ui, p, &mut d.port, text(l, &hint, invalid == Some(Field::Port))).changed()
                {
                    d.port_typed();
                }
                if d.is_native_port() {
                    native_port_note(ui, p, d);
                }
            });
        });
        ui.add_space(GAP);
        grid_row(ui, |ui| {
            field(ui, p, half, "User", |ui, l| {
                widgets::input(
                    ui,
                    p,
                    &mut d.user,
                    text(l, d.driver.user_hint(), invalid == Some(Field::User)),
                )
            });
            field(ui, p, half, "Password", |ui, l| {
                let mut buffer = d.password.clone().unwrap_or_default();
                let hint = if password_saved && d.password.is_none() { "saved" } else { "" };
                let options = text(l, hint, invalid == Some(Field::Password));
                let response = widgets::input(ui, p, &mut buffer, InputOpts { password: true, ..options });
                if to_password {
                    response.request_focus();
                }
                if response.changed() {
                    d.password = Some(buffer);
                    if let Some(missing) = missing {
                        *missing = None;
                    }
                } else if let Some(Some(words)) = missing {
                    let note = format!("{words} in the URL: type the real one");
                    let color = p.env(Environment::Staging).0;
                    ui.label(RichText::new(note).font(sans(11.5)).color(color));
                    return;
                }
                widgets::note_sans(ui, p, where_kept);
            });
        });
        ui.add_space(GAP);
        grid_row(ui, |ui| {
            field(ui, p, full, "Database", |ui, l| {
                let hint = match d.driver {
                    Driver::Postgres => "defaults to the user name",
                    // Required: the server's databases are a dropdown once connected.
                    Driver::Mysql | Driver::Mariadb | Driver::Sqlite | Driver::Duckdb => "",
                    Driver::Clickhouse => "default",
                };
                widgets::input(ui, p, &mut d.database, text(l, hint, invalid == Some(Field::Database)))
            });
        });
        ui.add_space(GAP);
        // PostgreSQL's modes, MySQL's and MariaDB's, and ClickHouse's, are lists of their own.
        grid_row(ui, |ui| {
            match d.driver {
                Driver::Postgres => {
                    let modes = PgSsl::ALL.map(|m| (m, m.label()));
                    tls_box(ui, p, half, ("SSL mode", "pg-ssl"), &mut d.pg_ssl, &modes);
                }
                Driver::Mysql | Driver::Mariadb | Driver::Sqlite | Driver::Duckdb => {
                    let modes = MyTls::ALL.map(|m| (m, m.label()));
                    tls_box(ui, p, half, ("TLS", "my-tls"), &mut d.my_tls, &modes);
                }
                Driver::Clickhouse => {
                    let (mut tls, modes) = (d.http_tls, HttpTls::ALL.map(|m| (m, m.label())));
                    tls_box(ui, p, half, ("TLS", "http-tls"), &mut tls, &modes);
                    if tls != d.http_tls {
                        d.set_http_tls(tls);
                    }
                }
            }
            field(ui, p, half, "Timeout (s)", |ui, l| {
                widgets::input(ui, p, &mut d.timeout, text(l, "10", invalid == Some(Field::Timeout)))
            });
        });
        if d.sends_password_openly() {
            ui.add_space(8.0);
            open_password_note(ui, p, d);
        }
    }

    fn file_section(&mut self, ui: &mut Ui, p: &Palette) {
        let invalid = self.view.invalid;
        let d = &mut self.view.draft;
        let duckdb = match d.driver {
            Driver::Duckdb => true,
            Driver::Sqlite | Driver::Postgres | Driver::Mysql | Driver::Mariadb | Driver::Clickhouse => false,
        };
        let (example, title) = if duckdb {
            ("~/path/to/database.duckdb", "Open DuckDB database")
        } else {
            ("~/path/to/database.sqlite3", "Open SQLite database")
        };
        self.section_heading(ui, p, "file");
        let path_id = self.path_id();
        let d = &mut self.view.draft;
        ui.add_space(8.0);
        let width = ui.available_width();
        field(ui, p, width, "Database file", |ui, l| {
            ui.horizontal(|ui| {
                let browse_width = 92.0;
                ui.allocate_ui(vec2(ui.available_width() - browse_width - GAP, 30.0), |ui| {
                    let options = text(l, example, invalid == Some(Field::Path));
                    widgets::input(ui, p, &mut d.path, InputOpts { id: Some(path_id), ..options });
                });
                if widgets::button(ui, p, Kind::Outline, "Browse…", true).clicked()
                    && let Some(picked) = picked_file(title, &d.path, None)
                {
                    d.path = picked;
                }
            });
        });
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 18.0;
            if duckdb {
                // Its own setting, the other way round (design/duckdb-form.html).
                let mut read_only = !d.allow_changes;
                ui.checkbox(&mut read_only, "Read-only");
                d.allow_changes = !read_only;
            } else {
                ui.checkbox(&mut d.read_only, "Read-only");
                ui.checkbox(&mut d.foreign_keys, "Foreign keys ON");
            }
        });
        ui.add_space(4.0);
        // DuckDB locks its files, so the box is about other programs too.
        let note = match (duckdb, d.allow_changes) {
            (true, false) => "other programs can read it meanwhile, but not change it",
            (true, true) => "while it's open here, no other program can open it",
            (false, _) => "opens an existing file; nothing is created",
        };
        widgets::note_sans(ui, p, note);
    }

    fn ssh_section(&mut self, ui: &mut Ui, p: &Palette) {
        let invalid = self.view.invalid;
        let where_kept = self.secrets.where_kept();
        let d = &mut self.view.draft;
        Frame::new()
            .fill(p.panel)
            .stroke(Stroke::new(1.0, p.panel_colors.border))
            .corner_radius(8)
            .inner_margin(Margin::symmetric(12, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.checkbox(&mut d.ssh_enabled, "Connect over SSH");
                if !d.ssh_enabled {
                    return;
                }
                ui.add_space(8.0);
                let half = half_of(ui.available_width());
                grid_row(ui, |ui| {
                    field(ui, p, half, "SSH host", |ui, l| {
                        widgets::input(
                            ui,
                            p,
                            &mut d.ssh_host,
                            text(l, "ssh.example.com", invalid == Some(Field::SshHost)),
                        )
                    });
                    field(ui, p, half, "SSH port", |ui, l| {
                        widgets::input(ui, p, &mut d.ssh_port, text(l, "22", invalid == Some(Field::SshPort)))
                    });
                });
                ui.add_space(GAP);
                grid_row(ui, |ui| {
                    field(ui, p, half, "SSH user", |ui, l| {
                        widgets::input(ui, p, &mut d.ssh_user, text(l, "", false))
                    });
                    field(ui, p, half, "Password or key passphrase", |ui, l| {
                        let mut buffer = d.ssh_secret.clone().unwrap_or_default();
                        let hint = if d.ssh_secret_saved && d.ssh_secret.is_none() { "saved" } else { "" };
                        let response = widgets::input(
                            ui,
                            p,
                            &mut buffer,
                            InputOpts { password: true, ..text(l, hint, false) },
                        );
                        if response.changed() {
                            d.ssh_secret = Some(buffer);
                        }
                        widgets::note_sans(ui, p, where_kept);
                    });
                });
                ui.add_space(GAP);
                field(ui, p, ui.available_width(), "Identity file", |ui, l| {
                    ui.horizontal(|ui| {
                        const BUTTON: f32 = 32.0;
                        ui.spacing_mut().item_spacing.x = GAP;
                        ui.allocate_ui(vec2(ui.available_width() - BUTTON - GAP, 30.0), |ui| {
                            widgets::input(
                                ui,
                                p,
                                &mut d.ssh_identity,
                                text(l, "SSH agent, then ~/.ssh", false),
                            )
                        });
                        let tip = "Choose a file";
                        let button = widgets::icon_button(ui, p, Icon::Folder, "Choose identity file");
                        if button.on_hover_text(tip).clicked()
                            && let Some(picked) =
                                picked_file("Choose an identity file", &d.ssh_identity, Some("~/.ssh"))
                        {
                            d.ssh_identity = picked;
                        }
                    });
                });
                ui.add_space(6.0);
                widgets::note_sans(ui, p, "The host and port above are as this SSH server sees them.");
            });
    }

    fn environment_section(&mut self, ui: &mut Ui, p: &Palette) {
        let unpicked = self.view.invalid == Some(Field::Environment);
        widgets::caps_sans(ui, p, "environment");
        ui.add_space(9.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 7.0;
            for env in Environment::ALL {
                let selected = self.view.draft.environment == Some(env);
                let chip = widgets::chip(ui, p, env.label(), selected, p.env(env));
                if unpicked {
                    let radius = chip.rect.height() / 2.0;
                    let outline = Stroke::new(1.0, p.err);
                    ui.painter().rect_stroke(chip.rect, radius, outline, StrokeKind::Outside);
                }
                if chip.clicked() {
                    self.view.draft.environment = Some(env);
                    // The message goes with what it asked for.
                    if unpicked {
                        self.view.invalid = None;
                        self.view.banner = None;
                    }
                }
            }
            if self.view.draft.environment.is_none() {
                ui.add_space(4.0);
                let color = p.env(Environment::Staging).0;
                ui.label(RichText::new("which is it?").font(sans(12.0)).color(color));
            }
        });
        if let Some(env) = self.view.draft.environment
            && let Some(note) = env.note()
        {
            ui.add_space(8.0);
            widgets::banner(ui, p.env(env), note, None);
        }
    }

    fn form_foot(&mut self, ui: &mut Ui, p: &Palette) {
        if let Some(banner) = &self.view.banner {
            let colors = if banner.ok { (p.ok, p.ok_tint) } else { (p.err, p.err_tint) };
            widgets::banner(ui, colors, &banner.title, banner.hint.as_deref());
            if let Some((key, connecting)) = banner.trust.clone() {
                ui.add_space(8.0);
                let label = if key.changed { "Trust the new key" } else { "Trust this server" };
                if widgets::button(ui, p, Kind::Outline, label, true).clicked() {
                    self.trust_host_key(key.fingerprint, connecting, ui.ctx());
                }
            }
            ui.add_space(10.0);
        }

        let testing = self.view.testing.is_some();
        let windows = self.view.selected.map_or(0, |id| self.windows_on(id));
        let server = match self.view.selected.and_then(|id| self.links.get(&id)) {
            Some(Link::Connected(probe)) => Some(Some(match windows {
                1 => format!("{} · 1 window", probe.server),
                n => format!("{} · {n} windows", probe.server),
            })),
            Some(Link::Connecting) => Some(None),
            _ => None,
        };
        let connected = matches!(server, Some(Some(_)));
        let connecting = matches!(server, Some(None));
        let can_save = self.is_dirty() || self.view.selected.is_none();
        let waking = self.view.draft.driver == Driver::Clickhouse
            && is_clickhouse_cloud(&self.view.draft.host)
            && self.view.began.is_some_and(|began| began.elapsed() > QUICK);

        ui.horizontal(|ui| {
            // The buttons first, from the right; the status line gets what's
            // left, cut short rather than drawn under them.
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if connected {
                    // Connect brings the open window forward.
                    let key = Some(widgets::enter_key(ui.ctx()));
                    if widgets::button_with_key(ui, p, Kind::Primary, "Open", key, true).clicked() {
                        self.connect(ui.ctx());
                    }
                    if widgets::button(ui, p, Kind::Outline, "Disconnect", true).clicked()
                        && let Some(id) = self.view.selected
                    {
                        self.request_disconnect(id, ui.ctx());
                    }
                } else {
                    let (label, key) = if connecting {
                        ("Connecting…", None)
                    } else {
                        ("Connect", Some(widgets::enter_key(ui.ctx())))
                    };
                    if widgets::button_with_key(ui, p, Kind::Primary, label, key, !connecting).clicked() {
                        self.connect(ui.ctx());
                    }
                }
                let label = if testing { "Testing…" } else { "Test connection" };
                if widgets::button(ui, p, Kind::Outline, label, !testing).clicked() {
                    self.test(ui.ctx());
                }
                if widgets::button(ui, p, Kind::Ghost, "Save", can_save).clicked() && self.save().is_some() {
                    self.notify(format!("Saved “{}”", self.view.draft.effective_name()));
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    let line = |ui: &mut Ui, text: &str| {
                        ui.add(
                            egui::Label::new(RichText::new(text).font(sans(12.0)).color(p.muted)).truncate(),
                        );
                    };
                    let busy = |ui: &mut Ui, what: &str| {
                        ui.add(egui::Spinner::new().size(12.0).color(p.accent));
                        line(ui, what);
                    };
                    match &server {
                        Some(Some(server)) => {
                            let (rect, _) = ui.allocate_exact_size(vec2(8.0, 8.0), egui::Sense::hover());
                            widgets::status_dot(ui, p, rect.center(), widgets::Dot::Ok);
                            line(ui, &format!("connected · {server}"));
                        }
                        _ if waking && (testing || connecting) => {
                            busy(ui, "ClickHouse Cloud may be waking the service up…");
                        }
                        Some(None) => busy(ui, "connecting…"),
                        None if testing => busy(ui, "testing…"),
                        None => {}
                    }
                });
            });
        });
    }
}

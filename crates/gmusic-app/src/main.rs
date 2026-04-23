mod ui;

use adw::prelude::*;
use gtk::gio;

const APP_ID: &str = "io.github.chryso.gmusic";

fn main() -> glib::ExitCode {
    glib::set_application_name("GMusic");
    glib::set_prgname(Some("GMusic"));
    gstreamer::init().expect("failed to initialize gstreamer");

    let app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_OPEN)
        .build();

    app.connect_activate(|app| {
        let window = ui::build(app).expect("failed to build gmusic window");
        window.present();
    });

    app.run()
}

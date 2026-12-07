//! "Feedback": the user writes a few words about the portal — something
//! that does not work, a tool that is missing, an idea —, and the imaging
//! team gets them by email, with who wrote them, from which machine and
//! when.
//!
//! The mail goes through the `sendmail` of the analysis machine, as the
//! reports of the other VENUS rust tools do (see `report.rs` in
//! `rust_normalization`): no service, no credentials. Nothing is logged or
//! kept here: the words leave by email, and that is all.

use eframe::egui;
use std::io::Write as _;

/// Who the feedback is sent to.
pub const RECIPIENT: &str = "j35@ornl.gov";
const SENDMAIL: &str = "/usr/sbin/sendmail";
/// How long the "Sent, thank you" window stays before it closes by itself
/// (seconds).
const SENT_SHOWN: f64 = 3.0;

fn default_reply_to() -> String {
    format!("{}@ornl.gov", crate::current_user())
}

/// Minimal sanity check before an address goes in a header.
fn valid_email(address: &str) -> bool {
    let a = address.trim();
    a.contains('@')
        && !a.starts_with('@')
        && !a.ends_with('@')
        && !a.contains(char::is_whitespace)
        && a.is_ascii()
}

/// Headers must be plain ASCII, on one line.
fn ascii_header(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_ascii() && !c.is_ascii_control() { c } else { ' ' })
        .collect()
}

/// The message as `sendmail -t` reads it.
fn message(reply_to: &str, subject: &str, body: &str) -> String {
    // (The charset is declared: the mail filtering may drop a message
    // whose text is not what its headers say.)
    format!(
        "To: {RECIPIENT}\nFrom: {from}\nReply-To: {reply}\nSubject: {subject}\nMIME-Version: 1.0\nContent-Type: text/plain; charset=UTF-8\nContent-Transfer-Encoding: 8bit\n\n{body}\n",
        from = ascii_header(&default_reply_to()),
        reply = ascii_header(reply_to),
        subject = ascii_header(subject),
    )
}

/// Hand the message to the local mail system. Returns once it is accepted
/// (queued).
fn send(message: &str) -> Result<(), String> {
    let mut child = std::process::Command::new(SENDMAIL)
        .args(["-oi", "-t"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot start {SENDMAIL}: {e}"))?;
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(message.as_bytes())
        .map_err(|e| format!("cannot write to sendmail: {e}"))?;
    let status = child.wait().map_err(|e| format!("waiting for sendmail: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("sendmail ended with {status}"))
    }
}

/// What the mail says besides the words of the user.
fn context(reply_to: &str) -> String {
    let user = crate::current_user();
    let name = crate::current_full_name();
    format!(
        "reply to     : {reply_to}\nuser         : {user}{name}\nmachine      : {host}\nwhen         : {when}\napplication  : Imaging Portal {version}",
        name = if name.is_empty() { String::new() } else { format!(" ({name})") },
        host = crate::current_host(),
        when = crate::local_iso_timestamp(crate::epoch_now()),
        version = env!("CARGO_PKG_VERSION"),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Closed,
    Open,
    /// Sent, or not: what to tell the user.
    Done,
}

/// The feedback of this run of the portal: its button and its window.
pub struct Feedback {
    state: State,
    text: String,
    reply_to: String,
    /// Give the text keyboard focus on the next frame (set on opening).
    focus_text: bool,
    outcome: Option<Result<(), String>>,
    /// When the mail was sent (egui clock): the thanks close by themselves
    /// `SENT_SHOWN` later.
    sent_at: Option<f64>,
}

impl Default for Feedback {
    fn default() -> Self {
        Self {
            state: State::Closed,
            text: String::new(),
            reply_to: default_reply_to(),
            focus_text: false,
            outcome: None,
            sent_at: None,
        }
    }
}

impl Feedback {
    /// The window is showing: the keys go to it, not to the list.
    pub fn is_open(&self) -> bool {
        self.state != State::Closed
    }

    /// The button of the toolbar.
    pub fn toolbar_button(&mut self, ui: &mut egui::Ui) {
        if ui
            .button("✉ Feedback")
            .on_hover_text(format!(
                "Something does not work, a tool is missing, or you have an idea? Say so in a few words: they go by email to the imaging team ({RECIPIENT})"
            ))
            .clicked()
            && self.state == State::Closed
        {
            self.outcome = None;
            self.sent_at = None;
            self.focus_text = true;
            self.state = State::Open;
        }
    }

    fn reply_address(&self) -> String {
        if valid_email(&self.reply_to) {
            self.reply_to.trim().to_owned()
        } else {
            default_reply_to()
        }
    }

    fn send(&mut self) {
        let text = self.text.trim();
        let first_line = text.lines().next().unwrap_or_default();
        let subject = format!(
            "[Imaging Portal] feedback from {}: {}",
            crate::current_user(),
            first_line.chars().take(70).collect::<String>()
        );
        let reply_to = self.reply_address();
        let body = format!("{text}\n\n---- what the portal adds ----\n{}", context(&reply_to));
        self.outcome = Some(send(&message(&reply_to, &subject, &body)));
        self.state = State::Done;
    }

    /// The window of the feedback.
    pub fn window(&mut self, ctx: &egui::Context) {
        if self.state == State::Closed {
            return;
        }
        let mut close = ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        let mut send = false;
        // The thanks go away by themselves after a few seconds.
        if let Some(sent_at) = self.sent_at {
            let left = SENT_SHOWN - (ctx.input(|i| i.time) - sent_at);
            if left <= 0.0 {
                close = true;
            } else {
                ctx.request_repaint_after(std::time::Duration::from_secs_f64(left));
            }
        }
        // A modal: the portal behind is dimmed and takes no click, so no
        // application is launched while the window is showing.
        egui::Modal::new(egui::Id::new("feedback_modal"))
            .show(ctx, |ui| {
                ui.set_width(520.0);
                ui.vertical_centered(|ui| {
                    ui.heading("Send feedback to the imaging team");
                });
                ui.separator();
                ui.add_space(4.0);
                if self.state == State::Done {
                    match &self.outcome {
                        Some(Ok(())) => {
                            ui.colored_label(
                                crate::theme::SUCCESS,
                                "✔ Sent to the imaging team. Thank you.",
                            );
                            ui.add_space(4.0);
                            ui.label(format!("They will answer at {}.", self.reply_address()));
                            ui.add_space(4.0);
                            ui.label(
                                egui::RichText::new("This window closes by itself.").weak(),
                            );
                        }
                        Some(Err(e)) => {
                            ui.colored_label(
                                crate::theme::DANGER,
                                format!("✖ It could not be sent: {e}"),
                            );
                            ui.add_space(4.0);
                            ui.label(format!(
                                "Your text is kept. Try again, or write to {RECIPIENT} directly."
                            ));
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                if ui.button("Back to my text").clicked() {
                                    self.state = State::Open;
                                    self.focus_text = true;
                                }
                                if ui.button("Close").clicked() {
                                    close = true;
                                }
                            });
                        }
                        None => close = true,
                    }
                    return;
                }
                ui.label(format!(
                    "Something does not work, a tool is missing, or you have an idea to make the portal better? Your words are sent by email to the imaging team ({RECIPIENT})."
                ));
                ui.add_space(6.0);
                let edit = ui.add(
                    egui::TextEdit::multiline(&mut self.text)
                        .desired_rows(8)
                        .desired_width(f32::INFINITY)
                        .hint_text(
                            "For example: I could not find the tool to combine my runs — I looked under “Prepare data”.",
                        ),
                );
                if self.focus_text {
                    edit.request_focus();
                    self.focus_text = false;
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label("Answer me at");
                    let edit = ui.add(
                        egui::TextEdit::singleline(&mut self.reply_to).desired_width(260.0),
                    );
                    if !valid_email(&self.reply_to) {
                        ui.painter().rect_stroke(
                            edit.rect,
                            2.0,
                            egui::Stroke::new(1.0, crate::theme::DANGER),
                            egui::StrokeKind::Outside,
                        );
                        ui.colored_label(crate::theme::DANGER, "not an address");
                    }
                });
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(
                        "Sent with your words: your user name, this machine and the time. Nothing else, and nothing is kept by the portal.",
                    )
                    .weak(),
                );
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    let size = egui::vec2(130.0, 34.0);
                    let cancel = egui::Button::new(egui::RichText::new("✖ Cancel").size(15.0))
                        .stroke(egui::Stroke::new(1.5, crate::theme::text_emphasis(ui.visuals())))
                        .min_size(size);
                    if ui
                        .add(cancel)
                        .on_hover_text(
                            "Nothing is sent; your text is kept until the portal is closed (Esc)",
                        )
                        .clicked()
                    {
                        close = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let ready = !self.text.trim().is_empty() && valid_email(&self.reply_to);
                        let label = egui::RichText::new("✉ Send")
                            .size(15.0)
                            .strong()
                            .color(crate::theme::TEXT_WHITE);
                        let button = egui::Button::new(label)
                            .fill(crate::theme::PRIMARY_RICH)
                            .min_size(size);
                        if ui
                            .add_enabled(ready, button)
                            .on_hover_text(format!("Send your words to {RECIPIENT}"))
                            .on_disabled_hover_text(
                                "Write a few words first, and give an address to answer you at",
                            )
                            .clicked()
                        {
                            send = true;
                        }
                    });
                });
            });
        if send {
            self.send();
            if matches!(self.outcome, Some(Ok(()))) {
                self.sent_at = Some(ctx.input(|i| i.time));
                ctx.request_repaint();
            }
        }
        if close {
            // What was sent is not offered again; what was not is kept.
            if matches!(self.outcome, Some(Ok(()))) {
                self.text.clear();
            }
            self.sent_at = None;
            self.state = State::Closed;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_message_has_its_headers_and_its_text() {
        let m = message("someone@ornl.gov", "a subject\nInjected: header", "the words — é");
        assert!(m.starts_with(&format!("To: {RECIPIENT}\nFrom: ")));
        assert!(m.contains("\nReply-To: someone@ornl.gov\n"));
        // A header stays on its line.
        assert!(m.contains("\nSubject: a subject Injected: header\n"));
        assert!(m.contains("charset=UTF-8") && m.ends_with("\n\nthe words — é\n"));
    }

    #[test]
    fn an_address_is_checked() {
        assert!(valid_email("abc@ornl.gov") && valid_email("  abc@ornl.gov "));
        assert!(!valid_email("abc") && !valid_email("@ornl.gov"));
        assert!(!valid_email("a b@ornl.gov") && !valid_email("abc@"));
    }

    /// Sends a real message to the imaging team: run it by hand, to check
    /// that the mail leaves this machine
    /// (`cargo test --release real_mail -- --ignored`).
    #[test]
    #[ignore]
    fn a_real_mail_leaves_this_machine() {
        let reply_to = default_reply_to();
        let body = format!(
            "TEST of the portal's “Feedback” (sent by the test of feedback.rs, not by a user).\n\n---- what the portal adds ----\n{}",
            context(&reply_to)
        );
        send(&message(&reply_to, "[Imaging Portal] TEST of Feedback", &body)).unwrap();
    }
}

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, h_flex, scroll::ScrollableElement as _, spinner::Spinner,
    v_flex,
};
use gpui_kit::{
    AppContext as _, Context, IntoElement, ParentElement as _, Render, SharedString, Styled as _,
    Window, div, prelude::FluentBuilder as _,
};
use thirai_client::Client;
use thirai_core::{CheckStatus, DoctorCheck};

use crate::text::error_message;

enum Report {
    Loading,
    Ready(Vec<DoctorCheck>),
    Failed(SharedString),
}

/// Environment checks, loaded when the dialog opens.
pub(crate) struct Diagnostics {
    report: Report,
}

impl Diagnostics {
    pub(crate) fn new(client: Client, cx: &mut Context<Self>) -> Self {
        cx.spawn(async move |this, cx| {
            let result = cx.background_spawn(async move { client.doctor() }).await;
            this.update(cx, |this, cx| {
                this.report = match result {
                    Ok(checks) => Report::Ready(checks),
                    Err(e) => Report::Failed(error_message(&e).into()),
                };
                cx.notify();
            })
            .ok();
        })
        .detach();
        Self {
            report: Report::Loading,
        }
    }
}

impl Render for Diagnostics {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let checks = match &self.report {
            Report::Loading => {
                return h_flex()
                    .gap_2()
                    .child(Spinner::new().small())
                    .child("Checking this computer")
                    .into_any_element();
            }
            Report::Failed(message) => return div().child(message.clone()).into_any_element(),
            Report::Ready(checks) => checks,
        };
        let theme = cx.theme();
        v_flex()
            .max_h_96()
            .gap_3()
            .children(checks.iter().map(|check| {
                let (icon, color, status) = match check.status {
                    CheckStatus::Pass => (IconName::CircleCheck, theme.success, "OK"),
                    CheckStatus::Warn => (IconName::TriangleAlert, theme.warning, "Limited"),
                    CheckStatus::Fail => (IconName::CircleX, theme.danger, "Problem"),
                };
                h_flex()
                    .items_start()
                    .gap_2()
                    .child(Icon::new(icon).small().text_color(color))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .text_sm()
                            .child(format!("{} · {status}", check.name))
                            .child(
                                div()
                                    .text_color(theme.muted_foreground)
                                    .child(check.detail.clone()),
                            )
                            .when_some(
                                check.hint.clone().filter(|h| !h.is_empty()),
                                |this, hint| this.child(hint),
                            ),
                    )
            }))
            .overflow_y_scrollbar()
            .into_any_element()
    }
}

use gpui_kit::component::{
    Disableable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    form::{Field, Form},
    h_flex,
    input::{Input, InputEvent, InputState},
    radio::RadioGroup,
};
use gpui_kit::{
    AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render, SharedString,
    Styled as _, Subscription, Window, prelude::FluentBuilder as _,
};
use thirai_client::Client;
use thirai_core::BackendKind;
use thirai_core::ipc::DevicesAddParams;

use crate::text::error_message;

const KINDS: [BackendKind; 2] = [BackendKind::Cast, BackendKind::Dlna];

/// Form that registers a TV which discovery cannot find.
pub(crate) struct AddTv {
    client: Client,
    kind_ix: usize,
    address: Entity<InputState>,
    adding: bool,
    error: Option<SharedString>,
    _subscription: Subscription,
}

impl AddTv {
    pub(crate) fn new(client: Client, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let address = cx.new(|cx| InputState::new(window, cx));
        let subscription =
            cx.subscribe_in(&address, window, |this, _, event, window, cx| match event {
                InputEvent::Change => {
                    this.error = None;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => this.add(window, cx),
                _ => {}
            });
        address.update(cx, |state, cx| state.focus(window, cx));
        Self {
            client,
            kind_ix: 0,
            address,
            adding: false,
            error: None,
            _subscription: subscription,
        }
    }

    fn add(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let address = self.address.read(cx).value().trim().to_string();
        if self.adding || address.is_empty() {
            return;
        }
        self.adding = true;
        self.error = None;
        cx.notify();

        let client = self.client.clone();
        let params = DevicesAddParams {
            backend: KINDS[self.kind_ix],
            address,
        };
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move { client.add_device(params) })
                .await;
            this.update_in(cx, |this, window, cx| {
                this.adding = false;
                match result {
                    Ok(_) => window.close_dialog(cx),
                    Err(e) => this.error = Some(error_message(&e).into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

impl Render for AddTv {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_empty = self.address.read(cx).value().trim().is_empty();
        let label = match KINDS[self.kind_ix] {
            BackendKind::Dlna => "Description URL",
            _ => "IP address",
        };
        Form::new()
            .child(
                Field::new().label("Type").child(
                    RadioGroup::horizontal("add-tv-kind")
                        .children(["Google Cast", "DLNA"])
                        .selected_index(Some(self.kind_ix))
                        .disabled(self.adding)
                        .on_change(cx.listener(|this, ix, _, cx| {
                            this.kind_ix = *ix;
                            this.error = None;
                            cx.notify();
                        })),
                ),
            )
            .child(
                Field::new()
                    .label(label)
                    .when_some(self.error.clone(), |field, error| field.error(error))
                    .child(Input::new(&self.address).disabled(self.adding)),
            )
            .footer(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("cancel-add-tv")
                            .outline()
                            .label("Cancel")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("confirm-add-tv")
                            .primary()
                            .label("Add")
                            .loading(self.adding)
                            .disabled(is_empty || self.adding)
                            .on_click(cx.listener(|this, _, window, cx| this.add(window, cx))),
                    ),
            )
    }
}

//! Small presentational pieces for the team page. Plain view-returning
//! functions (not `#[component]`s) — no state of their own beyond a local
//! text-input signal, no business logic (that lives in the use cases).

use crate::features::team::domain::entities::Member;
use crate::features::team::presentation::controllers::TeamController;
use clean_signals_leptos::dispatch;
use leptos::prelude::*;
use std::rc::Rc;

/// Renders one member row with an inline rename control.
///
/// `controller` is the `use_controller`-scoped handle from the page; renaming
/// goes through `controller.rename(...)` via `dispatch`, which is itself routed
/// through `ControllerCore::run_mutation` (single-flight/failure routing),
/// never called directly against a use case.
pub fn member_row(
    member: Member,
    controller: StoredValue<Rc<TeamController>, LocalStorage>,
) -> impl IntoView {
    let id = member.id.clone();
    let name_input = RwSignal::new(member.name.clone());
    // The save control is disabled while any rename is in flight.
    let rename_pending = controller.with_value(|c| {
        let state = c.rename_state;
        move || state.get().is_pending()
    });

    view! {
        <li class="member-row">
            <span class="member-name">{member.name.clone()}</span>
            " — "
            <span class="member-role">{member.role.clone()}</span>
            " ("
            <span class="member-email">{member.email.clone()}</span>
            ")"
            <input
                type="text"
                prop:value=move || name_input.get()
                on:input=move |ev| name_input.set(event_target_value(&ev))
            />
            <button
                prop:disabled=rename_pending
                on:click=move |_| {
                    let id = id.clone();
                    let name = name_input.get_untracked();
                    dispatch(controller, move |c| async move { c.rename(id, name).await });
                }
            >
                "Rename"
            </button>
        </li>
    }
}

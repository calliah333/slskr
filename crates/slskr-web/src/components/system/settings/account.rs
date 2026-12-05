//! Account: the Soulseek account, the profile peers see, and the web sign-in.

use leptos::prelude::*;

use super::fields::{Kind, Setting, use_form};
use crate::ui::{
    Icon,
    form::{Advanced, Section},
};

#[component]
pub fn SoulseekAccount() -> impl IntoView {
    let form = use_form();
    view! {
        <Section id="settings-soulseek" title="Soulseek account">
            <Setting key="soulseek.username" label="Username" kind=Kind::Text
                help="Create an account with the official client from slsknet.org first."/>
            <Setting key="soulseek.password" label="Password" kind=Kind::Secret { confirm: false }/>
            <Advanced open=Signal::derive(move || form.error("soulseek.server").is_some() || form.error("soulseek.connect").is_some())>
                <Setting key="soulseek.server" label="Server" kind=Kind::Mono/>
                <Setting key="soulseek.connect" label="Connect on start" kind=Kind::Toggle restart=true/>
            </Advanced>
        </Section>
    }
}

#[component]
pub fn Profile() -> impl IntoView {
    view! {
        <Section id="settings-profile" title="Profile">
            <Setting key="soulseek.description" label="Description" kind=Kind::TextArea/>
            <Setting key="soulseek.picture" label="Picture" kind=Kind::Mono
                placeholder="/path/to/picture.png"
                help="A path on the slskr machine."/>
            <Setting key="soulseek.rooms" label="Rooms to join" kind=Kind::List("Room name, then Enter")/>
        </Section>
    }
}

#[component]
pub fn WebLogin() -> impl IntoView {
    let form = use_form();
    view! {
        <Section id="settings-web" title="Web sign-in">
            <Setting key="web.username" label="Username" kind=Kind::Text/>
            <Setting key="web.password" label="Password" kind=Kind::Secret { confirm: true }
                help="At least 8 characters."/>
            <Show when=move || form.changes_sign_in()>
                <div class="alert alert--warning settings-signout-warning" role="note">
                    <Icon name="log-out"/>
                    <div class="alert__body">
                        <p>"Saving signs out every browser, including this one. Sign in again with the new credentials."</p>
                    </div>
                </div>
            </Show>
            <Setting key="web.session_ttl" label="Stay signed in for" kind=Kind::Duration
                help="Each use extends it; 5 minutes to 365 days."/>
            <Advanced open=Signal::derive(move || form.error("web.auth").is_some())>
                <Setting key="web.auth" label="Require sign-in" kind=Kind::Toggle restart=true
                    help="Off disables authentication: only for loopback or development."/>
            </Advanced>
        </Section>
    }
}

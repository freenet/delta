//! Notices, and the owner's dialog for moving a site to a longer address.

use crate::freenet_api::moving::{self, MoveStep, Preview, LEFTOVERS, MOVE};
use crate::freenet_api::second_format::is_carried;
use crate::state;
use delta_site_v2::{PageBody, POINTER_PAGE_ID};
use dioxus::prelude::*;

const BAR: &str = "px-4 md:px-6 py-3 border-b border-border-light bg-accent-soft text-sm text-text flex flex-col gap-2";
const LINK: &str = "text-sm text-accent font-medium hover:underline text-left";

/// Everything to say above the page: a notice, and what is left to do on this
/// site.
#[component]
pub fn Notices() -> Element {
    let notice = state::NOTICE.read().clone();
    rsx! {
        if let Some(text) = notice {
            div { class: BAR,
                p { "{text}" }
                button { class: LINK, onclick: move |_| *state::NOTICE.write() = None, "Dismiss" }
            }
        }
        SiteNotices {}
    }
}

#[component]
fn SiteNotices() -> Element {
    let Some(site) = state::current_site() else {
        return rsx! {};
    };
    // The editor holds text that is not saved yet, and these change pages.
    if *state::EDITING.read() || *state::SHOW_ADD_SITE.read() {
        return rsx! {};
    }
    let prefix = site.prefix.clone();
    let unfinished = moving::unfinished_move(&site);
    let old_links = moving::pages_with_old_links(&site).len();
    let leftovers = LEFTOVERS.read().get(&prefix).cloned();
    rsx! {
        if let Some(old) = unfinished {
            div { class: BAR,
                p { "The move of this site to its longer address is not finished, so the old address does not lead to the new one yet." }
                button {
                    class: LINK,
                    onclick: move |_| moving::prepare_move(old.clone()),
                    "Finish the move"
                }
            }
        }
        if old_links > 0 {
            div { class: BAR,
                p {
                    if old_links == 1 { "One page of this site links" } else { "{old_links} pages of this site link" }
                    " to a Delta site that has a new address."
                }
                button {
                    class: LINK,
                    onclick: move |_| moving::update_old_links(&prefix),
                    "Update the links"
                }
            }
        }
        if let Some(left) = leftovers {
            Leftovers { new: site.prefix.clone(), left }
        }
    }
}

#[component]
fn Leftovers(new: String, left: moving::Leftovers) -> Element {
    let old = left.old.clone();
    rsx! {
        if !left.late.is_empty() {
            div { class: BAR,
                p { "This site was changed at its old address after it moved. These pages are newer there:" }
                for page in left.late.iter() {
                    match &page.body {
                        PageBody::Live { title, content, .. } => rsx! {
                            PageText { key: "{page.id}", title: title.clone(), content: content.clone() }
                        },
                        PageBody::Deleted => rsx! {
                            p { key: "{page.id}", class: "text-text-muted-light", "Page {page.id} was deleted." }
                        },
                    }
                }
                button {
                    class: LINK,
                    onclick: move |_| moving::prepare_move(old.clone()),
                    "Bring these changes here"
                }
            }
        }
        if !left.left_out.is_empty() {
            div { class: BAR,
                p {
                    "These pages of the old site have numbers that the new address keeps for new pages. "
                    "Look at each one and choose whether to add it."
                }
                for (id, page) in left.left_out.iter() {
                    {
                        let id = *id;
                        let (add, skip) = (new.clone(), new.clone());
                        rsx! {
                            div { key: "{id}", class: "flex flex-col gap-1",
                                PageText { title: page.title.clone(), content: page.content.clone() }
                                div { class: "flex gap-4",
                                    button {
                                        class: LINK,
                                        onclick: move |_| moving::decide_left_out(&add, id, true),
                                        "Add as a new page"
                                    }
                                    button {
                                        class: LINK,
                                        onclick: move |_| moving::decide_left_out(&skip, id, false),
                                        "Leave it out"
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// A page's title, which opens to its unrendered text.
#[component]
fn PageText(title: String, content: String) -> Element {
    rsx! {
        details { class: "border border-border-light rounded-lg bg-panel px-3 py-2",
            summary { class: "text-sm text-text cursor-pointer", "{title}" }
            pre { class: "text-xs text-text-muted-light whitespace-pre-wrap max-h-40 overflow-y-auto mt-2", "{content}" }
        }
    }
}

#[component]
pub fn MoveDialog() -> Element {
    let Some((old, step)) = MOVE.read().clone() else {
        return rsx! {};
    };
    let close = move |_| *MOVE.write() = None;
    let working = matches!(step, MoveStep::Working(_));
    let retry = old.clone();
    rsx! {
        div {
            style: "position: absolute; inset: 0; background: rgba(0,0,0,0.5); display: flex; align-items: center; justify-content: center; z-index: 50;",
            div { class: "bg-panel rounded-xl shadow-lg w-[32rem] max-w-[90vw] max-h-[85vh] overflow-y-auto p-6 text-sm text-text flex flex-col gap-3",
                h2 { class: "text-lg font-semibold", "Move to a longer address" }
                match step {
                    MoveStep::Preparing => rsx! {
                        p { "Reading your copy of the site..." }
                    },
                    MoveStep::Preview(preview) => rsx! {
                        PreviewText { old: old.clone(), preview: *preview }
                    },
                    MoveStep::Working(what) => rsx! {
                        p { "{what}..." }
                        p { class: "text-text-muted-light", "Keep Delta open until this is done. If it is interrupted, you can continue later." }
                    },
                    MoveStep::Done(new) => rsx! {
                        p { "Your site now lives at this address:" }
                        p { class: "font-mono text-xs break-all", "{new}" }
                        p { class: "text-text-muted-light",
                            if state::SITES.read().get(&old).is_some_and(|s| s.state.deleted_pages.contains_key(&POINTER_PAGE_ID)) {
                                "Your other devices do not notice this move. Move the site there too, and it gets the same address. "
                            } else {
                                "Your other devices follow the move by themselves. "
                            }
                            "Export the site key again if you keep a copy of it."
                        }
                    },
                    MoveStep::Failed(why) => rsx! {
                        p { "{why}" }
                        button {
                            class: LINK,
                            onclick: move |_| moving::prepare_move(retry.clone()),
                            "Try again"
                        }
                    },
                }
                if !working {
                    div { class: "flex justify-end",
                        button { class: "btn-ghost px-4 py-2 text-sm", onclick: close, "Close" }
                    }
                }
            }
        }
    }
}

#[component]
fn PreviewText(old: String, preview: Preview) -> Element {
    let own = preview.own.clone();
    let site = &preview.own;
    let config = &site.config.config;
    let pages = site.pages.iter().filter(|(&id, _)| {
        id != POINTER_PAGE_ID && is_carried(id) && !site.deleted_pages.contains_key(&id)
    });
    rsx! {
        p {
            "The new address has about 33 characters instead of 10. Pages there also carry a second signature "
            "that is meant to withstand quantum computers."
        }
        p { "Check your site before you move it. These pages will move:" }
        p { class: "font-medium", "{config.name}" }
        if !config.description.is_empty() {
            p { class: "text-text-muted-light", "{config.description}" }
        }
        for (id, page) in pages {
            PageText { key: "{id}", title: page.title.clone(), content: page.content.clone() }
        }
        if preview.left_out > 0 {
            p {
                if preview.left_out == 1 { "One more page has" } else { "{preview.left_out} more pages have" }
                " a number that the new address keeps for new pages. After the move, Delta shows you what was left out, and you choose whether to add it."
            }
        }
        if preview.can_point {
            p { "Links to the old address will lead to the new one. You cannot undo this." }
        } else {
            p { class: "text-red-400",
                "An older version of Delta deleted the page that the old address needs for pointing to the new one. "
                "The site can still move, but links to the old address will not lead there, so you would have to tell your readers."
            }
        }
        button {
            class: "btn-primary px-4 py-3 text-sm",
            onclick: move |_| moving::start_move(old.clone(), own.clone()),
            "Move this site"
        }
    }
}

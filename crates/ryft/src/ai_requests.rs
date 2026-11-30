use std::collections::HashMap;

use gpui_kit::App;

use crate::workspace::AppServices;

#[derive(Default)]
pub(crate) struct Requests {
    revisions: HashMap<String, u64>,
}

pub(crate) fn invalidate(profile: &str, cx: &mut App) {
    let requests = &mut cx.global_mut::<AppServices>().ai_requests;
    *requests.revisions.entry(profile.to_owned()).or_default() += 1;
}

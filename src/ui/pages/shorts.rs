use crate::api::innertube::{self, SearchFilter};
use crate::i18n::t;
use crate::api::json::compact_number;
use crate::api::services;
use crate::api::types::*;
use crate::player::controller::{Player, PlayerEvent, player};
use crate::store;
use crate::ui::app::{Route, UiState, navigate};
use crate::ui::*;
use crate::ui::pages::watch::{CommentDraft, reply_count_label, reply_parents, thread_branch};
use crate::ui::widgets::{Load, comment_body, has_text_selection, selectable_text};
use gpui_kit::component::input::{Input, InputState};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

const SLIDE_DURATION: Duration = Duration::from_millis(280);

struct ShortSlide {
    previous: usize,
    started: Instant,
    frame: Option<Arc<RenderImage>>,
}

pub struct ShortsPage {
    player: Entity<Player>,
    list: Vec<VideoItem>,
    idx: usize,
    loading: bool,
    initial_play: bool,
    next_meta: Option<String>,
    votes: HashMap<String, services::Votes>,
    slide: Option<ShortSlide>,
    /// wheel / touchpad gesture tracking: one Short per gesture
    wheel_acc: f32,
    last_wheel: Instant,
    wheel_used: bool,
    continuation: Option<String>,
    /// `true` while the reel sequence feeds the list (its continuation is a reel token)
    reel_feed: bool,
    /// title / channel / comments token per Short (the feed only carries ids)
    meta: HashMap<String, WatchInfo>,
    show_comments: bool,
    /// the like or dislike just clicked and a click count, for its animation
    rating_pop: (i8, u64),
    comments: Option<Load<CommentPage>>,
    comments_for: String,
    comments_more: bool,
    /// opened reply threads, by comment id
    replies: HashMap<String, Load<(Vec<Comment>, Option<String>)>>,
    /// a comment or reply being written, and the comments whose like is being sent
    comment_draft: Option<CommentDraft>,
    sending_reactions: HashSet<String>,
    /// where the comments panel was drawn: the wheel scrolls comments there, not Shorts
    comments_bounds: std::rc::Rc<std::cell::Cell<Bounds<Pixels>>>,
    _sub: Subscription,
}

impl ShortsPage {
    pub fn new(start: Option<String>, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let playback = player(cx);
        let sub = cx.subscribe(&playback, |this: &mut Self, pl, ev: &PlayerEvent, cx| {
            if matches!(ev, PlayerEvent::Loaded) {
                if let Some(short) = this.list.get_mut(this.idx).filter(|v| v.title.trim().is_empty()) {
                    if let Some(video) = pl.read(cx).video.as_ref().filter(|v| v.id == short.id && !v.title.trim().is_empty()) {
                        short.title.clone_from(&video.title);
                        cx.notify();
                    }
                }
            }
            if matches!(ev, PlayerEvent::PlaybackReadyChanged) {
                cx.notify();
            }
            if matches!(ev, PlayerEvent::Ended) && store::settings_snapshot().shorts_autoadvance {
                if this.list.get(this.idx).zip(pl.read(cx).video.as_ref()).is_some_and(|(short, playing)| short.id == playing.id) {
                    this.step(1, cx);
                }
            }
        });
        cx.on_release(|this, cx| {
            this.clear_slide(None, cx);
            let l = store::settings_snapshot().loop_video;
            this.player.update(cx, |p, _| p.set_loop(l));
        })
        .detach();
        let mut s = Self {
            player: playback,
            list: Vec::new(),
            idx: 0,
            loading: true,
            initial_play: true,
            next_meta: None,
            votes: HashMap::new(),
            slide: None,
            wheel_acc: 0.0,
            last_wheel: Instant::now(),
            wheel_used: false,
            continuation: None,
            reel_feed: false,
            meta: HashMap::new(),
            show_comments: false,
            rating_pop: (0, 0),
            comments: None,
            comments_for: String::new(),
            comments_more: false,
            replies: HashMap::new(),
            comment_draft: None,
            sending_reactions: HashSet::new(),
            comments_bounds: Default::default(),
            _sub: sub,
        };
        let cur_playing = player(cx).read(cx).video.clone();
        let initial_id: Option<String> = if let Some(id) = &start {
            let item = match cur_playing {
                Some(mut v) if v.id == *id => {
                    v.is_short = true;
                    v
                }
                _ => VideoItem { id: id.clone(), is_short: true, thumbnail: innertube::default_thumb(id), ..Default::default() },
            };
            s.list.push(item);
            Some(id.clone())
        } else if let Some(mut v) = cur_playing.filter(|v| v.is_short) {
            let id = v.id.clone();
            v.is_short = true;
            s.list.push(v);
            Some(id)
        } else {
            None
        };
        cx.spawn(async move |this, cx| {
            let res = blocking(move || {
                // YouTube's own Shorts sequence: follow on from the opened/playing Short when present,
                // otherwise the account's recommendations or the last Short watched
                let seed = initial_id.or_else(|| {
                    (!crate::incognito::active())
                        .then(|| crate::store::history_list("", 60).into_iter().find(|h| h.video.is_short).map(|h| h.video.id))
                        .flatten()
                });
                let seeded = seed.as_deref().and_then(|s| innertube::shorts_feed(None, Some(s)).ok());
                let feed = seeded.filter(|(i, _)| !i.is_empty()).or_else(|| innertube::shorts_feed(None, None).ok());
                if let Some((items, cont)) = feed {
                    if !items.is_empty() {
                        return (items, cont, true);
                    }
                }
                // fallback: subscription shorts, then a shorts search
                let (feed, _) = if crate::incognito::active() {
                    (Vec::new(), None)
                } else {
                    crate::feed::cached_feed(None)
                };
                let mut out: Vec<VideoItem> = feed.into_iter().filter(|v| v.is_short).take(30).collect();
                let f = SearchFilter { duration: 1, kind: 1, ..Default::default() };
                let mut cont = None;
                if let Ok(p) = innertube::search("#shorts", &f) {
                    cont = p.continuation;
                    out.extend(p.items.into_iter().filter_map(|i| match i {
                        Item::Video(mut v) => {
                            v.is_short = true;
                            Some(v)
                        }
                        _ => None,
                    }));
                }
                (out, cont, false)
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                this.loading = false;
                let s = store::settings_snapshot();
                let mut seen: std::collections::HashSet<String> = this.list.iter().map(|v| v.id.clone()).collect();
                for v in res.0 {
                    if !store::is_filtered(&VideoItem { is_short: false, ..v.clone() }, &s) && seen.insert(v.id.clone()) {
                        this.list.push(v);
                    }
                }
                this.continuation = res.1;
                this.reel_feed = res.2;

                cx.notify();
            });
        })
        .detach();
        s
    }

    /// Shown again after another tab played its video in the shared player: play this
    /// page's Short again instead of showing that video in the Shorts frame (#417).
    pub fn resume(&mut self, cx: &mut Context<Self>) {
        if self.initial_play {
            return;
        }
        let Some(short) = self.list.get(self.idx) else { return };
        if self.player.read(cx).video.as_ref().map(|v| v.id.as_str()) != Some(short.id.as_str()) {
            self.play_current(cx);
        }
    }

    fn play_current(&mut self, cx: &mut Context<Self>) {
        self.initial_play = false;
        let Some(mut v) = self.list.get(self.idx).cloned() else { return };
        v.is_short = true;
        let pl = self.player.clone();
        pl.update(cx, |p, cx| {
            p.queue.clear();
            p.queue_pos = None;
            p.set_loop(!store::settings_snapshot().shorts_autoadvance);
            let same_playing = p.video.as_ref().map(|cur| cur.id.as_str()) == Some(v.id.as_str());
            if same_playing {
                if let Some(cur) = p.video.as_mut() {
                    cur.is_short = true;
                }
            } else {
                p.play(v.clone(), Some(0.0), cx);
            }
        });
        self.fetch_meta(v.id.clone(), cx);
        if self.show_comments {
            self.open_comments(cx);
        }
        if store::settings_snapshot().ryd && !self.votes.contains_key(&v.id) {
            let id = v.id.clone();
            cx.spawn(async move |this, cx| {
                let id2 = id.clone();
                if let Ok(vt) = blocking(move || services::ryd_votes(&id2)).await {
                    let _ = this.update(cx, |t, cx| {
                        t.votes.insert(id, vt);
                        cx.notify();
                    });
                }
            })
            .detach();
        }
        self.load_more_if_needed(cx);
        cx.notify();
    }

    fn load_more_if_needed(&mut self, cx: &mut Context<Self>) {
        if self.idx + 3 >= self.list.len() {
            if let Some(tok) = self.continuation.take() {
                let reel = self.reel_feed;
                cx.spawn(async move |this, cx| {
                    let res = blocking(move || {
                        if reel {
                            innertube::shorts_feed(Some(&tok), None)
                        } else {
                            innertube::search_continue(&tok).map(|p| {
                                let items = p
                                    .items
                                    .into_iter()
                                    .filter_map(|i| match i {
                                        Item::Video(mut v) => {
                                            v.is_short = true;
                                            Some(v)
                                        }
                                        _ => None,
                                    })
                                    .collect();
                                (items, p.continuation)
                            })
                        }
                    })
                    .await;
                    if let Ok((items, cont)) = res {
                        let _ = this.update(cx, |t, cx| {
                            t.continuation = cont;
                            let settings = store::settings_snapshot();
                            for v in items {
                                if !t.list.iter().any(|x| x.id == v.id) && !store::is_filtered(&VideoItem { is_short: false, ..v.clone() }, &settings) {
                                    t.list.push(v);
                                }
                            }
                            cx.notify();
                        });
                    }
                })
                .detach();
            }
        }
    }

    fn fetch_meta(&mut self, id: String, cx: &mut Context<Self>) {
        if self.meta.contains_key(&id) {
            return;
        }
        self.meta.insert(id.clone(), WatchInfo { id: id.clone(), ..Default::default() });
        cx.spawn(async move |this, cx| {
            let id2 = id.clone();
            let res = blocking(move || innertube::watch_next(&id2, None)).await;
            let _ = this.update(cx, |t, cx| {
                match res {
                    Ok(w) => {
                        if let Some(v) = t.list.iter_mut().find(|v| v.id == id) {
                            if v.title.is_empty() {
                                v.title = w.title.clone();
                            }
                            if v.channel_name.is_empty() {
                                v.channel_name = w.channel.name.clone();
                            }
                            if v.channel_id.is_none() && !w.channel.id.is_empty() {
                                v.channel_id = Some(w.channel.id.clone());
                            }
                            if v.channel_avatar.is_none() {
                                v.channel_avatar = w.channel.avatar.clone();
                            }
                            // it went into the history before its title was known
                            store::history_fill_details(v);
                        }
                        t.meta.insert(id.clone(), w);
                        let current = t.list.get(t.idx).map(|v| v.id == id).unwrap_or(false);
                        if t.show_comments && current && t.comments.is_none() {
                            t.comments_for.clear();
                            t.open_comments(cx);
                        }
                    }
                    Err(_) => {
                        t.meta.remove(&id);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Loads comments for the current Short into the side panel.
    fn open_comments(&mut self, cx: &mut Context<Self>) {
        let Some(v) = self.list.get(self.idx) else { return };
        let id = v.id.clone();
        self.show_comments = true;
        if self.comments_for == id && self.comments.is_some() {
            cx.notify();
            return;
        }
        self.comments_for = id.clone();
        self.replies.clear();
        self.comment_draft = None;
        let token = self.meta.get(&id).and_then(|w| w.comments_token.clone());
        let Some(token) = token else {
            // still waiting for the watch info, or comments are off
            let pending = self.meta.get(&id).map(|w| w.title.is_empty()).unwrap_or(true);
            self.comments = if pending { None } else { Some(Load::Error("Comments are turned off.".into())) };
            cx.notify();
            return;
        };
        self.comments = Some(Load::Loading);
        cx.spawn(async move |this, cx| {
            // through the signed-in session when there is one: its comments carry the
            // reply and like commands
            let res = blocking(move || innertube::account_comments(&token)).await;
            let _ = this.update(cx, |t, cx| {
                if t.comments_for == id {
                    let sort = t.meta.get(&id).map(|w| w.comments_sort.clone()).unwrap_or_default();
                    t.comments = Some(match res {
                        Ok(mut p) => {
                            if p.sort_top_token.is_none() && p.sort_new_token.is_none() {
                                (p.sort_top_token, p.sort_new_token) = sort;
                            }
                            Load::Ready(p)
                        }
                        Err(e) => Load::Error(e.to_string()),
                    });
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn load_comment_page(&mut self, token: String, append: bool, cx: &mut Context<Self>) {
        if self.comments_more {
            return;
        }
        self.comments_more = append;
        if !append {
            self.comments = Some(Load::Loading);
        }
        let id = self.comments_for.clone();
        cx.spawn(async move |this, cx| {
            let res = blocking(move || innertube::account_comments(&token)).await;
            let _ = this.update(cx, |t, cx| {
                t.comments_more = false;
                if t.comments_for != id {
                    return;
                }
                match (res, append) {
                    (Ok(mut p), false) => {
                        if p.sort_top_token.is_none() && p.sort_new_token.is_none() {
                            (p.sort_top_token, p.sort_new_token) = t.meta.get(&id).map(|w| w.comments_sort.clone()).unwrap_or_default();
                        }
                        t.comments = Some(Load::Ready(p))
                    }
                    (Err(e), false) => t.comments = Some(Load::Error(e.to_string())),
                    (res, true) => {
                        if let Some(Load::Ready(c)) = t.comments.as_mut() {
                            match res {
                                Ok(p) => {
                                    c.comments.extend(p.comments);
                                    c.continuation = p.continuation;
                                }
                                Err(_) => c.continuation = None,
                            }
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn load_replies(&mut self, comment_id: String, token: String, cx: &mut Context<Self>) {
        let append = matches!(self.replies.get(&comment_id), Some(Load::Ready(_)));
        if !append {
            self.replies.insert(comment_id.clone(), Load::Loading);
        }
        cx.spawn(async move |this, cx| {
            let res = blocking(move || innertube::account_comments(&token)).await;
            let _ = this.update(cx, |t, cx| {
                // closed while loading: leave it closed
                if !t.replies.contains_key(&comment_id) {
                    return;
                }
                match res {
                    Ok(p) => {
                        if let Some(Load::Ready((list, cont))) = t.replies.get_mut(&comment_id) {
                            list.extend(p.comments);
                            *cont = p.continuation;
                        } else {
                            t.replies.insert(comment_id, Load::Ready((p.comments, p.continuation)));
                        }
                    }
                    Err(e) => {
                        t.replies.insert(comment_id, Load::Error(e.to_string()));
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The signed-in session the open comments were loaded with, while it is still current.
    fn comment_account(&self) -> Option<Arc<()>> {
        self.comments.as_ref()?.ready()?.account.as_ref().filter(|account| crate::api::web::is_current_session(account)).cloned()
    }

    fn compose_comment(&mut self, parent: Option<String>, params: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(account) = self.comment_account() else { return };
        if self.comment_draft.as_ref().is_some_and(|draft| draft.sending) {
            return;
        }
        let hint = t(if parent.is_some() { "Write a reply" } else { "Write a comment" });
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(hint));
        window.focus(&input.read(cx).focus_handle(cx), cx);
        self.comment_draft = Some(CommentDraft { parent, params, account, input, sending: false });
        cx.notify();
    }

    fn submit_comment(&mut self, cx: &mut Context<Self>) {
        let Some(draft) = self.comment_draft.as_mut().filter(|draft| !draft.sending) else { return };
        if !crate::api::web::is_current_session(&draft.account) {
            return;
        }
        let text = draft.input.read(cx).value().to_string();
        if text.trim().is_empty() {
            return;
        }
        let (account, parent, params) = (draft.account.clone(), draft.parent.clone(), draft.params.clone());
        draft.sending = true;
        cx.notify();
        let short = self.comments_for.clone();
        cx.spawn(async move |this, cx| {
            let reply = parent.is_some();
            let result = blocking(move || {
                if reply { innertube::post_reply(&account, &params, &text) } else { innertube::post_comment(&account, &params, &text) }
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        this.comment_draft = None;
                        if this.comments_for == short {
                            let page = this.comments.as_ref().and_then(Load::ready);
                            match &parent {
                                // reopen the thread so the new reply shows
                                Some(id) => {
                                    let token = page.and_then(|p| p.comments.iter().find(|c| &c.id == id)).and_then(|c| c.replies_token.clone());
                                    if let Some(token) = token {
                                        this.replies.remove(id);
                                        this.load_replies(id.clone(), token, cx);
                                    }
                                }
                                // a new comment is first among the newest
                                None => {
                                    let token = page.and_then(|p| p.sort_new_token.clone()).or_else(|| this.meta.get(&short).and_then(|w| w.comments_token.clone()));
                                    if let Some(token) = token {
                                        this.replies.clear();
                                        this.load_comment_page(token, false, cx);
                                    }
                                }
                            }
                        }
                        toast(cx, t(if parent.is_some() { "Reply posted" } else { "Comment posted" }));
                    }
                    Err(_) => {
                        if let Some(draft) = this.comment_draft.as_mut() {
                            draft.sending = false;
                        }
                        toast(cx, t("Couldn't post the comment"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The box for writing a comment (`parent` None) or a reply to `parent`, while one is open.
    fn comment_editor(&self, parent: Option<&str>, cx: &mut Context<Self>) -> Option<AnyElement> {
        let draft = self.comment_draft.as_ref().filter(|draft| draft.parent.as_deref() == parent)?;
        if !crate::api::web::is_current_session(&draft.account) {
            return None;
        }
        Some(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(Input::new(&draft.input).disabled(draft.sending))
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap_2()
                        .child(pill("sh-comment-cancel", None, "Cancel", cx).when(!draft.sending, |button| {
                            button.on_click(cx.listener(|this, _, _, cx| {
                                this.comment_draft = None;
                                cx.notify();
                            }))
                        }))
                        .child(
                            pill("sh-comment-submit", Some("send"), if draft.sending { "Sending…" } else if parent.is_some() { "Reply" } else { "Post comment" }, cx)
                                .when(!draft.sending, |button| button.on_click(cx.listener(|this, _, _, cx| this.submit_comment(cx)))),
                        ),
                )
                .into_any_element(),
        )
    }

    fn toggle_comment_like(&mut self, comment: Comment, cx: &mut Context<Self>) {
        let Some(account) = self.comment_account() else { return };
        let id = comment.id;
        let liked = !comment.actions.liked;
        let actions = if liked { comment.actions.like } else { comment.actions.unlike };
        if actions.is_empty() || !self.sending_reactions.insert(id.clone()) {
            return;
        }
        cx.notify();
        cx.spawn(async move |this, cx| {
            let connection = account.clone();
            let result = blocking(move || innertube::react_to_comment(&connection, &actions)).await;
            let _ = this.update(cx, |this, cx| {
                this.sending_reactions.remove(&id);
                if result.is_ok() && crate::api::web::is_current_session(&account) {
                    let update = |c: &mut Comment| {
                        c.actions.liked = liked;
                        c.likes = if liked { &c.actions.liked_count } else { &c.actions.unliked_count }.clone();
                    };
                    if let Some(Load::Ready(page)) = this.comments.as_mut() {
                        page.comments.iter_mut().filter(|c| c.id == id).for_each(update);
                    }
                    for replies in this.replies.values_mut() {
                        if let Load::Ready((list, _)) = replies {
                            list.iter_mut().filter(|c| c.id == id).for_each(update);
                        }
                    }
                } else if result.is_err() {
                    toast(cx, t("Couldn't update the reaction"));
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// A reply and, hanging under it, the replies that answer it.
    fn reply_subtree(&mut self, list: &[Comment], parents: &[Option<usize>], i: usize, cx: &mut Context<Self>) -> AnyElement {
        let p = pal(cx);
        if store::is_blocked_comment(&list[i], &store::settings_snapshot()) {
            return div().into_any_element();
        }
        let kids: Vec<usize> = (i + 1..list.len()).filter(|&j| parents[j] == Some(i)).collect();
        let me = self.comment_row(&list[i], true, !kids.is_empty(), cx);
        if kids.is_empty() {
            return me;
        }
        let mut col = div().flex().flex_col().child(me);
        for (k, &j) in kids.iter().enumerate() {
            col = col.child(thread_branch(self.reply_subtree(list, parents, j, cx), k + 1 == kids.len(), 24., p.border));
        }
        col.into_any_element()
    }

    /// One comment; an opened one has its replies hanging under it on a thread line.
    fn comment_row(&mut self, c: &Comment, is_reply: bool, thread: bool, cx: &mut Context<Self>) -> AnyElement {
        let p = pal(cx);
        let cid = c.id.clone();
        let open = self.replies.contains_key(&c.id);
        let size = if is_reply { 24. } else { 32. };
        let a = avatar(c.author_avatar.as_deref(), px(size), &c.author, cx).into_any_element();
        let a = if thread || (!is_reply && open) {
            div().flex().flex_col().items_center().flex_none().child(a).child(div().flex_1().w(px(2.)).mt_1().bg(p.border)).into_any_element()
        } else {
            a
        };
        let toggle = c.replies_token.clone().filter(|_| !is_reply && !c.reply_count.is_empty() && c.reply_count != "0").map(|tok| {
            let cid2 = cid.clone();
            div()
                .id(SharedString::from(format!("scr-btn-{}", c.id)))
                .flex()
                .items_center()
                .gap_1()
                .text_color(p.link)
                .font_weight(FontWeight::MEDIUM)
                .cursor_pointer()
                .child(icon(if open { "chevron-up" } else { "chevron-down" }).size_4().text_color(p.link))
                .child(reply_count_label(&c.reply_count))
                .on_click(cx.listener(move |t, _, _, cx| {
                    if t.replies.remove(&cid2).is_some() {
                        cx.notify();
                    } else {
                        t.load_replies(cid2.clone(), tok.clone(), cx);
                    }
                }))
        });
        let el = div()
            .flex()
            .gap_3()
            .child(a)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_xs()
                            .child(div().font_weight(FontWeight::SEMIBOLD).text_color(p.text).child(c.author.clone()))
                            .child(div().text_color(p.text2).child(c.published.clone())),
                    )
                    .child(div().text_sm().text_color(p.text).child(comment_body(format!("sct-{}", c.id), c, cx)))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .text_xs()
                            .text_color(p.text2)
                            .child({
                                let can_react = self.comment_account().is_some()
                                    && !self.sending_reactions.contains(&c.id)
                                    && !(if c.actions.liked { &c.actions.unlike } else { &c.actions.like }).is_empty();
                                let comment = c.clone();
                                div()
                                    .id(SharedString::from(format!("sh-comment-like-{}", c.id)))
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .p_1()
                                    .rounded_md()
                                    .child(icon("thumbs-up").size_4().text_color(if c.actions.liked { p.link } else { p.text2 }))
                                    .child(c.likes.clone())
                                    .when(can_react, |button| {
                                        button
                                            .cursor_pointer()
                                            .hover(move |s| s.bg(p.hover))
                                            .on_click(cx.listener(move |this, _, _, cx| this.toggle_comment_like(comment.clone(), cx)))
                                    })
                            })
                            .when_some(c.actions.reply.clone().filter(|_| self.comment_account().is_some()), |d, params| {
                                let id = c.id.clone();
                                d.child(
                                    div()
                                        .id(SharedString::from(format!("sh-comment-reply-{}", c.id)))
                                        .px_2()
                                        .py_1()
                                        .rounded_full()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.text)
                                        .cursor_pointer()
                                        .hover(move |s| s.bg(p.hover))
                                        .active(move |s| s.bg(p.pressed()))
                                        .child(t("Reply"))
                                        .on_click(cx.listener(move |this, _, window, cx| this.compose_comment(Some(id.clone()), params.clone(), window, cx))),
                                )
                            })
                            .when(c.hearted, |d| d.child(icon("heart").size_4().text_color(rgb(0xff0033))))
                            .child({
                                let comment = c.clone();
                                div()
                                    .id(SharedString::from(format!("sh-comment-block-{}", c.id)))
                                    .px_2()
                                    .py_1()
                                    .rounded_full()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text)
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(p.hover))
                                    .child(t("Block"))
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        store::block_commenter(&comment);
                                        toast(cx, t("Commenter blocked. Manage in Settings \u{2192} Content filters"));
                                        cx.notify();
                                    }))
                            })
                            .children(toggle),
                    )
                    .children(self.comment_editor(Some(&c.id), cx)),
            )
            .into_any_element();
        let Some(r) = self.replies.get(&c.id) else { return el };
        let r: Option<Result<(Vec<Comment>, Option<String>), String>> = match r {
            Load::Loading => None,
            Load::Error(e) => Some(Err(e.clone())),
            Load::Ready((l, c)) => Some(Ok((l.clone(), c.clone()))),
        };
        let mut col = div().flex().flex_col();
        match r {
            None => col = col.child(thread_branch(spinner(cx).into_any_element(), true, size, p.border)),
            Some(Err(e)) => col = col.child(thread_branch(div().text_xs().text_color(p.text2).child(e).into_any_element(), true, size, p.border)),
            Some(Ok((list, cont))) => {
                // replies to replies nest under the reply they answer
                let parents = reply_parents(&list);
                let roots: Vec<usize> = (0..list.len()).filter(|&i| parents[i].is_none()).collect();
                for (k, &i) in roots.iter().enumerate() {
                    let last = k + 1 == roots.len() && cont.is_none();
                    col = col.child(thread_branch(self.reply_subtree(&list, &parents, i, cx), last, size, p.border));
                }
                if let Some(tok) = cont {
                    col = col.child(thread_branch(
                        div()
                            .id(SharedString::from(format!("scr-more-{cid}")))
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.link)
                            .cursor_pointer()
                            .child(t("Show more replies"))
                            .on_click(cx.listener(move |t, _, _, cx| t.load_replies(cid.clone(), tok.clone(), cx)))
                            .into_any_element(),
                        true,
                        size,
                        p.border,
                    ));
                }
            }
        }
        div().flex().flex_col().child(el).child(col).into_any_element()
    }

    fn render_comments(&mut self, h: Pixels, cx: &mut Context<Self>) -> AnyElement {
        let p = pal(cx);
        let ready = self.comments.as_ref().and_then(|c| c.ready());
        let count = ready.and_then(|c| c.count_text.clone());
        let top_tok = ready.and_then(|c| c.sort_top_token.clone());
        let new_tok = ready.and_then(|c| c.sort_new_token.clone());
        let sort_chip = |id: &'static str, label: &'static str, tok: Option<String>, cx: &mut Context<Self>| {
            let p = pal(cx);
            div()
                .id(id)
                .px_3()
                .py_1()
                .rounded_full()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .bg(p.chip)
                .text_color(p.text)
                .cursor_pointer()
                .hover(move |s| s.bg(p.hover))
                .child(label)
                .when_some(tok, |d, tok| d.on_click(cx.listener(move |t, _, _, cx| t.load_comment_page(tok.clone(), false, cx))))
        };
        let header = div()
            .flex()
            .flex_col()
            .gap_2()
            .px_4()
            .py_3()
            .border_b_1()
            .border_color(p.border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .gap_2()
                            .child(div().text_base().font_weight(FontWeight::BOLD).text_color(p.text).child(t("Comments")))
                            .when_some(count, |d, c| d.child(div().text_sm().text_color(p.text2).child(c))),
                    )
                    .child(icon_button("sh-cm-close", "x", cx).on_click(cx.listener(|t, _, _, cx| {
                        t.show_comments = false;
                        cx.notify();
                    }))),
            )
            .when(top_tok.is_some() || new_tok.is_some(), |d| {
                d.child(div().flex().gap_2().child(sort_chip("sh-cm-top", t("Top"), top_tok, cx)).child(sort_chip("sh-cm-new", t("Newest"), new_tok, cx)))
            });
        let mut body = div().id("sh-cm-list").flex_1().min_h_0().overflow_y_scroll().px_4().py_3().flex().flex_col().gap_4();
        // like the watch page: write a comment, or what it takes to be able to
        if let Some(page) = ready {
            if let Some(editor) = self.comment_editor(None, cx) {
                body = body.child(editor);
            } else if let Some(params) = page.create_params.clone().filter(|_| self.comment_account().is_some()) {
                body = body.child(
                    div().flex().child(
                        pill("sh-comment-compose", Some("message-square"), "Write a comment", cx)
                            .on_click(cx.listener(move |this, _, window, cx| this.compose_comment(None, params.clone(), window, cx))),
                    ),
                );
            } else if self.comment_account().is_none() && crate::api::web::connected() {
                if let Some(token) = self.meta.get(&self.comments_for).and_then(|w| w.comments_token.clone()) {
                    body = body.child(div().flex().child(
                        pill("sh-comment-reload", Some("refresh-cw"), "Reload comments", cx)
                            .on_click(cx.listener(move |this, _, _, cx| this.load_comment_page(token.clone(), false, cx))),
                    ));
                }
            } else if !crate::api::web::connected() {
                body = body.child(div().flex().child(
                    pill("sh-comment-connect", Some("circle-user"), "Connect to post comments", cx)
                        .on_click(|_, _, cx| crate::ui::app::open_web_sign_in(cx)),
                ));
            }
        }
        match &self.comments {
            None | Some(Load::Loading) => body = body.child(div().py_8().flex().justify_center().child(spinner(cx))),
            Some(Load::Error(e)) => body = body.child(div().text_sm().text_color(p.text2).child(t(e).to_string())),
            Some(Load::Ready(page)) => {
                let (list, more) = (page.comments.clone(), page.continuation.clone());
                if list.is_empty() {
                    body = body.child(div().text_sm().text_color(p.text2).child(t("No comments yet.")));
                }
                let s = store::settings_snapshot();
                for c in list.iter().filter(|c| !store::is_blocked_comment(c, &s)) {
                    body = body.child(self.comment_row(c, false, false, cx));
                }
                if let Some(tok) = more {
                    body = body.child(
                        div()
                            .id("sh-cm-more")
                            .py_2()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.link)
                            .cursor_pointer()
                            .child(if self.comments_more { t("Loading…") } else { t("Show more comments") })
                            .on_click(cx.listener(move |t, _, _, cx| t.load_comment_page(tok.clone(), true, cx))),
                    );
                }
            }
        }
        div()
            .flex()
            .flex_col()
            .w(px(380.))
            .h(h)
            .rounded_xl()
            .overflow_hidden()
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .child(header)
            .child(body)
            .into_any_element()
    }

    fn scroll_shorts(&mut self, ev: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        // A touchpad swipe is a stream of small deltas and a wheel notch one big one.
        // Sum them, move one Short past a threshold, and ignore the rest of that
        // gesture (it ends after a short pause).
        if !cx.global::<UiState>().fullscreen && self.show_comments && self.comments_bounds.get().contains(&window.mouse_position()) {
            return;
        }
        let dy: f32 = ev.delta.pixel_delta(window.line_height()).y.into();
        if self.last_wheel.elapsed() > Duration::from_millis(220) {
            self.wheel_acc = 0.0;
            self.wheel_used = false;
        }
        self.last_wheel = Instant::now();
        if self.wheel_used {
            return;
        }
        self.wheel_acc += dy;
        if self.wheel_acc.abs() >= 48.0 {
            let d = if self.wheel_acc < 0.0 { 1 } else { -1 };
            self.wheel_acc = 0.0;
            self.wheel_used = true;
            self.step(d, cx);
        }
    }

    fn clear_slide(&mut self, window: Option<&mut Window>, cx: &mut App) {
        if let Some(frame) = self.slide.take().and_then(|slide| slide.frame) {
            cx.drop_image(frame, window);
        }
    }

    pub fn step(&mut self, direction: i32, cx: &mut Context<Self>) {
        let Some(next) = self.idx.checked_add_signed(direction as isize) else { return };
        if next >= self.list.len() || self.slide.is_some() {
            return;
        }
        if !cx.reduce_motion() {
            let pl = player(cx);
            let playing = pl.read(cx);
            let frame = if !playing.audio_only && !playing.loading && playing.video.as_ref().is_some_and(|v| v.id == self.list[self.idx].id) {
                playing.frame.clone()
            } else {
                None
            };
            self.slide = Some(ShortSlide { previous: self.idx, started: Instant::now(), frame });
        }
        self.idx = next;
        self.play_current(cx);
    }
}

impl Render for ShortsPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = pal(cx);
        let ui = *cx.global::<UiState>();
        let pl = player(cx);
        let playing = pl.read(cx);
        let ready = playing.playback_ready && self.list.get(self.idx).zip(playing.video.as_ref()).is_some_and(|(short, video)| short.id == video.id);
        crate::player::shorts_preload::update(&self.list[self.idx..], playing.quality, playing.audio_only, ready);
        if self.initial_play && !self.list.is_empty() {
            // Let the page paint before initializing mpv, including when opening a Short by URL.
            cx.on_next_frame(window, |page, _, cx| {
                if page.initial_play && crate::ui::app::is_current_page(cx.entity_id(), cx) {
                    page.play_current(cx);
                }
            });
        }
        if ready {
            if let Some(id) = self.list.get(self.idx + 1).map(|v| &v.id).filter(|id| self.next_meta.as_ref() != Some(*id)).cloned() {
                self.next_meta = Some(id.clone());
                self.fetch_meta(id, cx);
            }
        }
        if !self.initial_play || self.list.is_empty() {
            self.load_more_if_needed(cx);
        }
        if self.list.is_empty() {
            crate::ui::slot::clear_slot(cx);
            return div().size_full().flex().items_center().justify_center().child(if self.loading { spinner(cx).into_any_element() } else { empty_state("zap", "No Shorts found", "", cx).into_any_element() }).into_any_element();
        }
        let v = self.list[self.idx].clone();
        let rem = window.rem_size();
        let yt_layout = store::settings_snapshot().shorts_yt_layout;
        let available_h = if ui.fullscreen { ui.viewport.height.max(px(240.)) } else { (ui.viewport.height - px(88.)).max(px(400.)) };
        let video_w = available_h * (9. / 16.);
        // Use the space beside the video first. On small windows give the title its own row.
        let side_space = if ui.fullscreen {
            (ui.viewport.width - video_w) * 0.5 - rem * 2.
        } else {
            let comments_w = if self.show_comments { px(380.) + rem } else { px(0.) };
            ui.content_width - video_w - comments_w - rem * 9.
        };
        // a title column narrower than this wrapped a word or two per line and split
        // hashtags mid-word, in either layout
        let below = side_space < rem * 12.;
        let info_width = if yt_layout { px(250.) } else { side_space.min(px(250.)) };
        let compact_channel = below && !ui.fullscreen && !v.channel_name.is_empty();
        let caption_h = rem * if compact_channel { 4.5 } else { 3.5 };
        let h = if below { available_h - caption_h } else { available_h };
        let w = (h * (9. / 16.)).min(ui.viewport.width);
        let title = |color: Hsla| {
            selectable_text(SharedString::from(format!("shorts-title-{}", v.id)), v.title.clone())
                .min_w_0()
                .text_base()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(color)
                .text_ellipsis().line_clamp(if below { 2 } else { 4 })
        };
        let video_column = |video: Div| {
            div().w(w).min_w_0().flex().flex_col().child(video).when(below, |d| {
                d.child(
                    div().w_full().h(caption_h).pt_1()
                        .child(title(if ui.fullscreen { white() } else { p.text }))
                        .when(compact_channel, |d| {
                            let channel = v.channel_id.clone();
                            d.child(div().id("shorts-caption-channel").text_xs().text_color(p.text2).truncate()
                                .child(gpui_kit::base::SelectableText::new(SharedString::from(format!("sh-ch-cap-{}", v.id)), v.channel_name.clone()))
                                .when_some(channel, |d, id| d.cursor_pointer().on_click(move |_, window, cx| {
                                    if has_text_selection(window, cx) {
                                        return;
                                    }
                                    navigate(Route::Channel(id.clone()), window, cx)
                                })))
                        }),
                )
            })
        };
        // Warm the next cover in the same cache the player uses while waiting for its first frame.
        if let Some(next) = self.list.get(self.idx + 1).filter(|_| ready) {
            let images = cx.global::<image_cache::Images>().0.clone();
            images.update(cx, |cache, cx| {
                cache.load(&Resource::Uri(next.thumbnail.clone().into()), window, cx);
            });
        }
        let mut offset = px(0.);
        let mut outgoing = None;
        if let Some(slide) = &self.slide {
            let progress = slide.started.elapsed().as_secs_f32() / SLIDE_DURATION.as_secs_f32();
            if progress < 1. && !cx.reduce_motion() {
                let stride = (h + px(16.)) * if self.idx > slide.previous { 1. } else { -1. };
                offset = stride * (1. - ease_in_out(progress));
                let old = &self.list[slide.previous];
                let (source, fit) = match slide.frame.as_ref() {
                    Some(frame) => (ImageSource::Render(frame.clone()), ObjectFit::Contain),
                    None => (ImageSource::from(old.thumbnail.clone()), ObjectFit::Cover),
                };
                outgoing = Some(
                    div()
                        .absolute()
                        .top(offset - stride)
                        .size_full()
                        .when(!ui.fullscreen, |d| d.rounded_xl())
                        .overflow_hidden()
                        .bg(black())
                        .child(img(source).absolute().size_full().object_fit(fit)),
                );
                window.request_animation_frame();
            } else {
                self.clear_slide(Some(window), cx);
            }
        }
        let cards = div().relative().w(w).h(h).children(outgoing);
        let current = div()
            .absolute()
            .top(offset)
            .size_full()
            .when(!ui.fullscreen, |d| d.rounded_xl())
            .overflow_hidden()
            .bg(black())
            .child(crate::ui::slot::player_slot(cx));
        if ui.fullscreen {
            return div()
                .id("shorts-fs")
                .relative()
                .size_full()
                .bg(black())
                .flex()
                .items_center()
                .justify_center()
                .on_scroll(cx.listener(Self::scroll_shorts))
                .when(!below, |d| d.child(
                    div().absolute().right((ui.viewport.width + w) * 0.5 + rem).bottom_4().w(side_space.min(px(250.))).child(title(white())),
                ))
                .child(video_column(cards.child(current)))
                .into_any_element();
        }
        let votes = self.votes.get(&v.id).cloned();
        let cid = v.channel_id.clone();
        let watch_id = v.id.clone();
        let share_id = v.id.clone();
        // like and dislike work like the watch page's: saved here, and on the
        // YouTube account when signed in (#284)
        let rating = store::rating(&v.id);
        let pop = self.rating_pop;
        let action_on = |id: &'static str, ic: &'static str, label: String, active: bool, cx: &App| {
            let p = pal(cx);
            // like / dislike: a solid thumb in the same grey circle, as on youtube.com
            let thumb = match ic {
                "thumbs-up" => Some(1),
                "thumbs-down" => Some(-1),
                _ => None,
            };
            let glyph = match thumb {
                Some(value) => super::watch::rating_icon(value, rating, pop, p.text, px(24.)),
                None => icon(ic).size_6().text_color(if active { p.accent } else { p.text }).into_any_element(),
            };
            div()
                .id(id)
                .flex()
                .flex_col()
                .items_center()
                .gap_1()
                .cursor_pointer()
                .child(
                    div()
                        .id(SharedString::from(format!("{id}-circle")))
                        .flex()
                        .items_center()
                        .justify_center()
                        .size_12()
                        .rounded_full()
                        .bg(if active && thumb.is_none() { p.hover } else { p.chip })
                        .hover(move |s| s.bg(p.hover))
                        .active(move |s| s.bg(p.pressed()))
                        .child(glyph),
                )
                .child(div().text_xs().font_weight(FontWeight::MEDIUM).text_color(p.text).child(label))
        };
        let action = |id: &'static str, ic: &'static str, label: String, cx: &App| action_on(id, ic, label, false, cx);
        let page = cx.entity().downgrade();
        let rate = |r: i8| {
            let id = v.id.clone();
            let page = page.clone();
            move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                let now = if store::rating(&id) == r { 0 } else { r };
                super::watch::set_rating(&id, now, cx);
                let _ = page.update(cx, |this, _| this.rating_pop = (now, this.rating_pop.1 + 1));
                cx.refresh_windows();
            }
        };
        let comments_panel = self.show_comments.then(|| self.render_comments(h, cx));
        // beside the video when it fits; on a narrow window the panel opens over the
        // page's right side instead (it pushed the video off the left edge and covered it)
        let beside = ui.content_width >= w + px(380.) + rem * 10.;
        let (panel_beside, panel_over) = match comments_panel {
            Some(panel) if beside => (Some(panel), None),
            other => (None, other),
        };
        let comments_bounds = self.comments_bounds.clone();
        let tracked = move |panel: AnyElement| {
            let b = comments_bounds.clone();
            div()
                .relative()
                .flex_none()
                .child(canvas(move |bounds, _, _| b.set(bounds), |_, _, _, _| {}).absolute().size_full())
                .child(panel)
        };
        let can_up = self.idx > 0;
        let can_down = self.idx + 1 < self.list.len();
        let st = store::settings_snapshot();
        let edge_nav = yt_layout && st.shorts_edge_nav;
        let show_subscribe = yt_layout && st.shorts_show_subscribe;
        let show_dislike = !yt_layout || st.shorts_show_dislike;
        let dislike_btn = show_dislike.then(|| {
            action_on(
                "sh-dislike",
                "thumbs-down",
                votes.as_ref().map(|v| compact_number(v.dislikes + (rating == -1) as u64)).unwrap_or_else(|| t("Dislike").into()),
                rating == -1,
                cx,
            )
            .on_click(rate(-1))
        });
        let info_panel = (!below).then(|| {
            let meta = self.meta.get(&v.id);
            let cid_yt = cid.clone();
            let ch = meta
                .filter(|m| !m.channel.id.is_empty())
                .map(|m| m.channel.clone())
                .or_else(|| {
                    cid.clone().map(|id| ChannelItem {
                        id,
                        name: v.channel_name.clone(),
                        avatar: v.channel_avatar.clone(),
                        handle: None,
                        subscribers_text: None,
                        video_count_text: None,
                        description: None,
                    })
                });
            let subs_text = ch.as_ref().and_then(|c| c.subscribers_text.clone()).filter(|s| !s.is_empty() && !store::settings_snapshot().hide_subscriber_counts);
            let sub_btn = if show_subscribe {
                ch.as_ref().map(|c| crate::ui::cards::subscribe_button("sh-sub".into(), c, store::is_subscribed(&c.id), cx))
            } else {
                None
            };
            let meta_line = meta.filter(|_| yt_layout).and_then(|m| {
                let parts: Vec<&str> = [m.views_text.as_str(), m.date_text.as_str()].into_iter().filter(|s| !s.is_empty()).collect();
                (!parts.is_empty()).then(|| parts.join(" • "))
            });
            div()
                .w(info_width)
                .min_w_0()
                .h(h)
                .flex()
                .flex_col()
                .justify_end()
                .gap_3()
                .pb_4()
                .child(
                    div()
                        .id("sh-chan-yt")
                        .flex()
                        .items_center()
                        .gap_2()
                        .cursor_pointer()
                        .on_click(move |_, window, cx| {
                            if has_text_selection(window, cx) {
                                return;
                            }
                            if let Some(c) = cid_yt.clone() {
                                navigate(Route::Channel(c), window, cx);
                            }
                        })
                        .child(avatar(v.channel_avatar.as_deref(), px(36.), &v.channel_name, cx))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .min_w_0()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.text)
                                        .truncate()
                                        .child(gpui_kit::base::SelectableText::new(SharedString::from(format!("sh-ch-name-{}", v.id)), v.channel_name.clone())),
                                )
                                .when_some(subs_text, |d, t| d.child(div().text_xs().text_color(p.text2).truncate().child(t))),
                        ),
                )
                .when_some(sub_btn, |d, btn| d.child(div().flex().items_center().child(btn)))
                .child(title(p.text))
                .when_some(meta_line, |d, t| d.child(selectable_text(SharedString::from(format!("sh-meta-{}", v.id)), t).text_xs().text_color(p.text2)))
        });
        div()
            .id("shorts")
            .size_full()
            .relative()
            .flex()
            .items_center()
            .justify_center()
            // Balance the wider title column when there is room beside the controls.
            .when(!below && !self.show_comments, |d| d.pr((side_space - info_width).clamp(px(0.), rem * 4.)))
            .gap_4()
            .on_scroll(cx.listener(Self::scroll_shorts))
            .children(info_panel)
            .child(video_column(cards.child(current)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .justify_end()
                    .h(h)
                    .gap_4()
                    .pb_4()
                    .child(
                        action_on(
                            "sh-like",
                            "thumbs-up",
                            votes
                                .as_ref()
                                .map(|v| compact_number(v.likes + (rating == 1) as u64))
                                .or_else(|| self.meta.get(&v.id).and_then(|w| w.likes_text.clone()).filter(|s| s.chars().any(|c| c.is_ascii_digit())))
                                .unwrap_or_else(|| t("Like").into()),
                            rating == 1,
                            cx,
                        )
                        .on_click(rate(1)),
                    )
                    .when_some(dislike_btn, |d, btn| d.child(btn))
                    .child({
                        let n = self.meta.get(&v.id).and_then(|w| w.comment_count_text.clone()).filter(|s| !s.is_empty()).unwrap_or_else(|| t("Comments").into());
                        action("sh-comments", "message-square", n, cx).on_click(cx.listener(|t, _, _, cx| {
                            if t.show_comments {
                                t.show_comments = false;
                                cx.notify();
                            } else {
                                t.open_comments(cx);
                            }
                        }))
                    })
                    .child(action("sh-share", "share-2", t("Share").into(), cx).on_click(move |_, _, cx| copy_to_clipboard(format!("https://youtube.com/shorts/{share_id}"), cx)))
                    .child(action("sh-watch", "monitor-play", t("Open video").into(), cx).on_click(move |_, window, cx| {
                        navigate(Route::Watch { id: watch_id.clone(), playlist: None, start: None }, window, cx)
                    })),
            )
            .when_some(panel_beside, |d, panel| d.child(tracked(panel)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .when(edge_nav, |d| d.absolute().right(px(24.)).top_0().bottom_0().justify_center())
                    .child(icon_button("sh-up", "arrow-up", cx).size_12().bg(p.chip).when(!can_up, |d| d.opacity(0.3)).on_click(cx.listener(|t, _, _, cx| t.step(-1, cx))))
                    .child(icon_button("sh-down", "arrow-down", cx).size_12().bg(p.chip).when(!can_down, |d| d.opacity(0.3)).on_click(cx.listener(|t, _, _, cx| t.step(1, cx)))),
            )
            .when_some(panel_over, |d, panel| {
                // deferred: the player is drawn over the page, and the panel goes over it
                d.child(deferred(div().absolute().top_0().bottom_0().right(rem).flex().items_center().child(tracked(panel).shadow_2xl().rounded_xl())).with_priority(1))
            })
            .into_any_element()
    }
}

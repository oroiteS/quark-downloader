use super::*;

#[derive(Clone, Default)]
pub(super) struct LoginSnapshot {
    pub session: Option<Arc<Session>>,
    pub revision: u64,
    account: AccountInfo,
    avatar: Option<Arc<Image>>,
    capacity: Option<(u64, u64)>,
    refreshing: bool,
    verified: bool,
    scan_id: u64,
    scanning: bool,
    qr: Option<Arc<Image>>,
    message: String,
}

impl LoginSnapshot {
    pub fn restore() -> Arc<Mutex<Self>> {
        let saved = load_cookie(&default_cookie_path()).ok().flatten();
        let account = saved
            .as_ref()
            .and_then(|_| load_account_profile())
            .unwrap_or_default();
        let path = saved.as_ref().map(|_| default_cookie_path());
        let session = saved
            .or_else(|| std::env::var("FEIWU_COOKIE").ok())
            .filter(|s| !s.trim().is_empty())
            .map(|value| Arc::new(Session::new(value, path)));
        if let Some(session) = &session {
            session.keep_alive();
        }
        let state = Arc::new(Mutex::new(Self {
            session,
            account,
            ..Self::default()
        }));
        refresh_profile(&state);
        state
    }

    pub fn name(&self) -> &str {
        if self.session.is_none() {
            "未登录"
        } else if !self.account.nickname.is_empty() {
            &self.account.nickname
        } else if self.refreshing {
            "正在读取账号…"
        } else if self.verified {
            "昵称暂不可用"
        } else {
            "登录待确认"
        }
    }

    fn storage(&self) -> String {
        match self.capacity {
            Some((total, used)) => format!("{} / {}", space(used), space(total)),
            None if self.session.is_none() => "登录后显示空间".into(),
            None if self.refreshing => "正在读取空间…".into(),
            None => "空间暂不可用".into(),
        }
    }

    fn cancel_scan(&mut self) {
        self.scan_id += 1;
        self.scanning = false;
        self.qr = None;
        self.message.clear();
    }

    fn avatar(&self, side: f32, p: &Palette) -> gpui::Div {
        let fallback = self
            .account
            .nickname
            .graphemes(true)
            .next()
            .map(str::to_owned);
        let palette = *p;
        let placeholder = move || {
            let frame = div()
                .size(px(side))
                .flex()
                .items_center()
                .justify_center()
                .bg(palette.accent_soft)
                .text_color(palette.accent);
            match &fallback {
                Some(first) => frame.text_size(px(side * 0.43)).child(first.clone()),
                None => frame.child(icon("user", palette.accent, side * 0.56)),
            }
        };
        let frame = div()
            .size(px(side))
            .flex_shrink_0()
            .rounded_full()
            .overflow_hidden();
        match &self.avatar {
            Some(image) => frame.child(
                img(image.clone())
                    .size(px(side))
                    .rounded_full()
                    .object_fit(gpui::ObjectFit::Cover)
                    .with_fallback(move || placeholder().into_any_element()),
            ),
            None => frame.child(placeholder()),
        }
    }

    fn details(&self, p: &Palette, compact: bool) -> gpui::Div {
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.))
            .gap_1()
            .child(
                div()
                    .text_sm()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .truncate()
                    .child(if compact {
                        self.name().to_owned()
                    } else {
                        "网盘空间".to_owned()
                    }),
            )
            .when_some(self.capacity, |el, (total, used)| {
                el.child(
                    div()
                        .w_full()
                        .h(px(5.))
                        .rounded_full()
                        .bg(p.surface_alt)
                        .child(
                            div()
                                .h_full()
                                .rounded_full()
                                .bg(p.accent)
                                .w(relative((used as f32 / total as f32).clamp(0., 1.))),
                        ),
                )
            })
            .child(div().text_xs().text_color(p.muted).truncate().child(
                if !compact && let Some((total, used)) = self.capacity {
                    format!("已用 {}，共 {}", space(used), space(total))
                } else {
                    self.storage()
                },
            ))
    }

    pub fn card(&self, p: &Palette, cx: &mut Context<DownloaderView>) -> impl IntoElement {
        control("user-card", p)
            .h(px(82.))
            .w_full()
            .px(px(8.))
            .gap_2()
            .child(self.avatar(36., p))
            .child(self.details(p, true))
            .child(icon("menu", p.muted, 16.))
            .on_click(cx.listener(DownloaderView::toggle_user_menu))
    }
}

fn space(bytes: u64) -> String {
    if bytes < 1024 * 1024 * 1024 {
        return format_bytes(bytes);
    }
    let gb = bytes as f64 / 1024_f64.powi(3);
    if gb >= 1024. {
        format!("{:.2} TB", gb / 1024.)
    } else {
        format!("{gb:.2} GB")
    }
}

impl DownloaderView {
    pub(super) fn show_login(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.page = Page::Login;
        self.user_menu_open = false;
        cx.notify();
    }

    pub(super) fn logout(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let mut state = self.login.lock().unwrap();
        let remove = || -> AnyResult<()> {
            if let Err(error) = fs::remove_file(default_cookie_path())
                && error.kind() != std::io::ErrorKind::NotFound
            {
                return Err(error.into());
            }
            Ok(())
        };
        if state
            .session
            .as_ref()
            .map_or_else(remove, |old| old.close_with(remove))
            .is_err()
        {
            state.message = "无法清除本地登录信息，请检查文件权限后重试。".into();
        } else {
            let _ = fs::remove_file(account_profile_path());
            *state = LoginSnapshot {
                revision: state.revision + 1,
                scan_id: state.scan_id + 1,
                ..Default::default()
            };
        }
        self.user_menu_open = false;
        self.page = Page::Login;
        cx.notify();
    }

    fn start_login(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let mut state = self.login.lock().unwrap();
        if state.scanning {
            return;
        }
        state.cancel_scan();
        state.scanning = true;
        state.message = "正在获取二维码…".into();
        let id = state.scan_id;
        let shared = self.login.clone();
        thread::spawn(move || {
            let result = tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(scan(&shared, id));
            if let Err(error) = result {
                let mut login = shared.lock().unwrap();
                if id == login.scan_id {
                    login.cancel_scan();
                    login.message = error.to_string();
                }
            }
        });
        cx.notify();
    }

    fn close_login(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.login.lock().unwrap().cancel_scan();
        cx.notify();
    }

    fn refresh_account(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        refresh_profile(&self.login);
        cx.notify();
    }

    fn open_drive(&mut self, event: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.show_home(event, window, cx);
        self.select_drive_tab(event, window, cx);
    }

    pub(super) fn render_login(
        &self,
        login: &LoginSnapshot,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let signed_in = login.session.is_some();
        let qr_area = div()
            .size(px(264.))
            .rounded_lg()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_4()
            .bg(p.surface_alt)
            .text_sm()
            .text_color(p.muted);
        let qr_area = if let Some(image) = &login.qr {
            qr_area.child(img(image.clone()).size(px(264.)).rounded_lg())
        } else if signed_in && !login.scanning {
            qr_area.child(login.avatar(88., p)).child(
                div()
                    .max_w(px(238.))
                    .truncate()
                    .text_color(p.text)
                    .text_lg()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(login.name().to_owned()),
            )
        } else {
            qr_area
                .child(icon("qr", p.muted, 62.))
                .child(if login.scanning {
                    "正在连接夸克…"
                } else {
                    "用手机夸克扫码登录"
                })
        };
        let action = if login.scanning {
            button("login-close", "取消扫码", p).on_click(cx.listener(Self::close_login))
        } else if signed_in {
            button("switch-account", "切换账号", p).on_click(cx.listener(Self::start_login))
        } else {
            primary("login-start", "获取二维码", p).on_click(cx.listener(Self::start_login))
        };
        let info = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.))
            .gap_4()
            .child(
                div()
                    .text_lg()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(if login.scanning {
                        "扫码登录"
                    } else if signed_in {
                        if login.verified {
                            "已登录夸克网盘"
                        } else {
                            "当前账号"
                        }
                    } else {
                        "登录夸克网盘"
                    }),
            );
        let info = if login.scanning || !signed_in {
            info.when(!login.scanning, |el| el.child("点击「获取二维码」。"))
                .child("打开手机上的夸克，使用「扫一扫」扫描左侧二维码。")
                .child("在手机上确认登录，完成后就能查看网盘文件。")
                .when(signed_in, |el| {
                    el.child(
                        div()
                            .text_sm()
                            .text_color(p.muted)
                            .child("确认新账号前，仍使用当前账号。"),
                    )
                })
        } else {
            info.child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(login.details(p, false)),
            )
            .when(!login.verified && !login.refreshing, |el| {
                el.child(
                    div()
                        .text_color(p.danger)
                        .child("暂时无法确认登录状态，请刷新资料或重新扫码。"),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        primary("login-drive", "打开我的网盘", p)
                            .on_click(cx.listener(Self::open_drive)),
                    )
                    .when(!login.refreshing, |el| {
                        el.child(
                            button("profile-refresh", "刷新资料", p)
                                .on_click(cx.listener(Self::refresh_account)),
                        )
                    }),
            )
        };
        div()
            .flex()
            .flex_col()
            .gap_5()
            .p(px(32.))
            .child(heading("登录"))
            .child(
                div()
                    .flex()
                    .gap_6()
                    .p(px(24.))
                    .rounded_lg()
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_shrink_0()
                            .gap_4()
                            .child(qr_area)
                            .child(action),
                    )
                    .child(info.when(!login.message.is_empty(), |el| {
                        el.child(
                            div()
                                .text_sm()
                                .text_color(if login.scanning { p.accent } else { p.danger })
                                .child(login.message.clone()),
                        )
                    })),
            )
    }
}

async fn scan(shared: &Arc<Mutex<LoginSnapshot>>, id: u64) -> AnyResult<()> {
    let mut session = QrLogin::start()
        .await
        .context("无法获取二维码，请检查网络后重试。")?;
    let svg = QrCode::new(session.scan_url().as_bytes())
        .context("二维码生成失败，请重试。")?
        .render::<qrcode::render::svg::Color>()
        .quiet_zone(true)
        .module_dimensions(8, 8)
        .build();
    {
        let mut state = shared.lock().unwrap();
        if state.scan_id != id {
            return Ok(());
        }
        state.qr = Some(Arc::new(Image::from_bytes(
            ImageFormat::Svg,
            svg.into_bytes(),
        )));
        state.message = "等待扫码…".into();
    }
    loop {
        QrLogin::wait_poll_interval().await;
        if shared.lock().unwrap().scan_id != id {
            return Ok(());
        }
        let poll = session
            .poll()
            .await
            .context("连接中断，请重新获取二维码。")?;
        {
            let mut state = shared.lock().unwrap();
            if state.scan_id != id {
                return Ok(());
            }
            match poll.state {
                QrState::Waiting => continue,
                QrState::Scanned => {
                    state.message = "已扫码，请在手机上确认。".into();
                    continue;
                }
                QrState::Invalid | QrState::Expired | QrState::Timeout => {
                    anyhow::bail!("二维码已失效，请重新获取。")
                }
                QrState::GotTicket => {
                    state.message = "正在登录…".into();
                    state.qr = None;
                }
            }
        }
        let ticket = poll.ticket.context("请重新扫码登录。")?;
        let (cookie, account) = session
            .exchange_cookie_with_info(&ticket)
            .await
            .context("登录失败，请重新扫码。")?;
        {
            let mut state = shared.lock().unwrap();
            if state.scan_id != id {
                return Ok(());
            }
            let save = || save_cookie(&default_cookie_path(), &cookie);
            state
                .session
                .as_ref()
                .map_or_else(save, |old| old.close_with(save))
                .context("无法保存登录信息，请检查文件权限。")?;
            let session = Arc::new(Session::new(cookie, Some(default_cookie_path())));
            session.keep_alive();
            *state = LoginSnapshot {
                session: Some(session),
                account,
                revision: state.revision + 1,
                verified: true,
                scan_id: id,
                ..Default::default()
            };
            save_account_profile(&state.account);
        }
        refresh_profile(shared);
        return Ok(());
    }
}

fn refresh_profile(shared: &Arc<Mutex<LoginSnapshot>>) {
    let mut state = shared.lock().unwrap();
    let Some(session) = state.session.clone() else {
        return;
    };
    if state.refreshing {
        return;
    }
    state.refreshing = true;
    let revision = state.revision;
    let shared = shared.clone();
    thread::spawn(move || {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let (account, capacity) =
                tokio::join!(fetch_account_info(&session), fetch_capacity(&session));
            let avatar_url = {
                let mut state = shared.lock().unwrap();
                if state.revision != revision {
                    return;
                }
                state.verified = account.is_ok() || capacity.is_ok();
                if let Ok(info) = account {
                    if !info.nickname.is_empty() {
                        state.account.nickname = info.nickname;
                    }
                    if !info.avatar_url.is_empty() && info.avatar_url != state.account.avatar_url {
                        state.avatar = None;
                        state.account.avatar_url = info.avatar_url;
                    }
                    save_account_profile(&state.account);
                }
                state.capacity = capacity.ok();
                state.refreshing = false;
                state.account.avatar_url.clone()
            };
            if let Some(image) = fetch_avatar(&avatar_url).await {
                let mut state = shared.lock().unwrap();
                if state.revision == revision && state.account.avatar_url == avatar_url {
                    state.avatar = Some(image);
                }
            }
        });
    });
}

// GPUI 默认 HTTP 客户端不加载远程图片。独立请求头像，不携带账号凭据。
async fn fetch_avatar(value: &str) -> Option<Arc<Image>> {
    let url = url::Url::parse("https://pan.quark.cn/")
        .ok()?
        .join(value)
        .ok()?;
    if value.is_empty() || !matches!(url.scheme(), "https" | "http") || !url.has_host() {
        return None;
    }
    let mut url = url;
    url.set_scheme("https").ok()?;
    let client = reqwest::Client::builder()
        .https_only(true)
        .timeout(Duration::from_secs(10))
        .build()
        .ok()?;
    let mut response = client
        .get(url)
        .header(reqwest::header::REFERER, "https://pan.quark.cn/")
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if bytes.len() + chunk.len() > 4 * 1024 * 1024 {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    let format = if bytes.starts_with(b"\xff\xd8\xff") {
        ImageFormat::Jpeg
    } else if bytes.starts_with(b"\x89PNG") {
        ImageFormat::Png
    } else if bytes.get(8..12) == Some(&b"WEBP"[..]) {
        ImageFormat::Webp
    } else if bytes.starts_with(b"GIF8") {
        ImageFormat::Gif
    } else {
        return None;
    };
    Some(Arc::new(Image::from_bytes(format, bytes)))
}

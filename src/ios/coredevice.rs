use std::time::{Duration, Instant};

use idevice::core_device::hid::{
    ButtonState, IndigoHidClient, KeyboardUsage, TOUCHSCREEN_STATE_CONTACT,
    TOUCHSCREEN_STATE_RELEASE, UniversalHidServiceClient,
};
use idevice::core_device::{
    AppServiceClient, CallInfoBlob, DisplayServiceClient, ImageFormat, PasteboardServiceClient,
    ScreenCaptureServiceClient, build_screen_audio_offer, build_screen_video_offer,
    build_start_audio_parameters, build_start_video_parameters,
};
use idevice::core_device_proxy::CoreDeviceProxy;
use idevice::dvt::remote_server::RemoteServerClient;
use idevice::dvt::screenshot::ScreenshotClient;
use idevice::installation_proxy::InstallationProxyClient;
use idevice::lockdown::LockdownClient;
use idevice::provider::UsbmuxdProvider;
use idevice::rsd::RsdHandshake;
use idevice::services::wda::WdaClient;
use idevice::tcp::handle::{AdapterHandle, UdpSocketHandle};
use idevice::usbmuxd::{UsbmuxdAddr, UsbmuxdConnection};
use idevice::{IdeviceService, ReadWrite, RsdService};
use serde_json::{Value, json};

use crate::errors::{PhontrolError, Result};
use crate::ios::rax::{RAX_SERVICE_NAME, RaxSession};
use crate::ios::wda::parse_wda_source_xml;
use crate::ios::{mach_24mhz_ticks_from_nanos, parse_ios_major_version, pixel_to_hid_norm};
use crate::screen::Element;

const CLIENT_SUPPORTED_FEATURES: u64 = 140;
const MEDIA_STREAM_IDLE_SECS: u64 = 30;

struct ActiveMediaStream {
    client: DisplayServiceClient<Box<dyn ReadWrite>>,
    _audio_udp: UdpSocketHandle,
    _video_udp: UdpSocketHandle,
    last_used: Instant,
}

/// Persistent in-process session for a physical iPhone (iOS 27+ CoreDevice with
/// automatic WDA fallback for iOS 17.4–26).
pub struct CoreDeviceSession {
    pub udid: String,
    pub os_version: String,
    pub model: String,
    pub name: String,
    provider: UsbmuxdProvider,
    adapter: Option<AdapterHandle>,
    handshake: Option<RsdHandshake>,
    media_stream: Option<ActiveMediaStream>,
    rax: Option<RaxSession>,
    wda_session_id: Option<String>,
    hid_epoch: Instant,
    screen_w: i32,
    screen_h: i32,
    points_w: i32,
    points_h: i32,
}

impl CoreDeviceSession {
    pub async fn connect(udid: &str) -> Result<Self> {
        let mut mux = UsbmuxdConnection::default().await.map_err(|e| {
            PhontrolError::device(
                "usbmuxd_unavailable",
                format!("Failed connecting to usbmuxd: {e}. Ensure Apple Mobile Device Support / usbmuxd is running."),
            )
        })?;
        let dev = mux.get_device(udid).await.map_err(|e| {
            PhontrolError::device(
                "device_unavailable",
                format!("iOS device {udid:?} not found via usbmuxd: {e}"),
            )
        })?;
        let addr = UsbmuxdAddr::from_env_var().unwrap_or_default();
        let provider = dev.to_provider(addr, "phontrol");

        let mut os_version = String::new();
        let mut model = String::new();
        let mut name = String::new();
        if let Ok(mut lc) = LockdownClient::connect(&provider).await {
            if let Ok(v) = lc.get_value(Some("ProductVersion"), None).await
                && let Some(s) = v.as_string()
            {
                os_version = s.to_string();
            }
            if let Ok(v) = lc.get_value(Some("ProductType"), None).await
                && let Some(s) = v.as_string()
            {
                model = s.to_string();
            }
            if let Ok(v) = lc.get_value(Some("DeviceName"), None).await
                && let Some(s) = v.as_string()
            {
                name = s.to_string();
            }
        }

        let mut sess = Self {
            udid: udid.to_string(),
            os_version,
            model,
            name,
            provider,
            adapter: None,
            handshake: None,
            media_stream: None,
            rax: None,
            wda_session_id: None,
            hid_epoch: Instant::now(),
            screen_w: 0,
            screen_h: 0,
            points_w: 0,
            points_h: 0,
        };

        // Prefer CoreDevice tunnel on iOS 17+ (required for iOS 27+ zero-WDA path).
        let _ = sess.ensure_tunnel().await;
        Ok(sess)
    }

    fn is_ios27_plus(&self) -> bool {
        parse_ios_major_version(&self.os_version).is_some_and(|v| v >= 27)
    }

    fn hid_timestamp(&self) -> u64 {
        mach_24mhz_ticks_from_nanos(self.hid_epoch.elapsed().as_nanos())
    }

    /// Query whether iOS Developer Mode is enabled via AMFI/lockdown (works even without a tunnel).
    pub async fn check_developer_mode(&self) -> Option<bool> {
        if let Ok(mut amfi) = idevice::amfi::AmfiClient::connect(&self.provider).await
            && let Ok(enabled) = amfi.get_developer_mode_status().await
        {
            return Some(enabled);
        }
        if let Ok(mut mux) = UsbmuxdConnection::default().await
            && let Ok(pair_rec) = mux.get_pair_record(&self.udid).await
            && let Ok(mut lc) = LockdownClient::connect(&self.provider).await
            && lc.start_session(&pair_rec).await.is_ok()
            && let Ok(v) = lc
                .get_value(
                    Some("DeveloperModeStatus"),
                    Some("com.apple.security.mac.amfi"),
                )
                .await
        {
            return v.as_boolean();
        }
        None
    }

    async fn developer_mode_disabled_error(&self, action: &str) -> Option<PhontrolError> {
        if self.check_developer_mode().await == Some(false) {
            return Some(PhontrolError::device(
                "ios_developer_mode_disabled",
                format!(
                    "Cannot {action}: Developer Mode is OFF on this iPhone (iOS {}). Enable Settings -> Privacy & Security -> Developer Mode, reboot, and reconnect over USB.",
                    self.os_version
                ),
            ));
        }
        None
    }

    pub async fn ensure_tunnel(&mut self) -> Result<()> {
        if self.adapter.is_some() && self.handshake.is_some() {
            return Ok(());
        }
        let proxy = CoreDeviceProxy::connect(&self.provider)
            .await
            .map_err(|e| {
                PhontrolError::device(
                    "coredevice_unavailable",
                    format!("CoreDeviceProxy failed (enable Developer Mode on iPhone): {e}"),
                )
            })?;
        let rsd_port = proxy.tunnel_info().server_rsd_port;
        let adapter = proxy
            .create_software_tunnel()
            .map_err(|e| {
                PhontrolError::device(
                    "coredevice_tunnel_error",
                    format!("Software tunnel failed: {e}"),
                )
            })?
            .to_async_handle();
        let mut adapter = adapter;
        let stream = adapter.connect(rsd_port).await.map_err(|e| {
            PhontrolError::device("rsd_connect_error", format!("RSD connect failed: {e}"))
        })?;
        let handshake = RsdHandshake::new(stream).await.map_err(|e| {
            PhontrolError::device("rsd_handshake_error", format!("RSD handshake failed: {e}"))
        })?;
        self.adapter = Some(adapter);
        self.handshake = Some(handshake);
        Ok(())
    }

    /// Stop the display media stream when idle so banking apps / camera aren't held.
    pub async fn maybe_stop_idle_stream(&mut self) {
        if let Some(ref mut ms) = self.media_stream
            && ms.last_used.elapsed() >= Duration::from_secs(MEDIA_STREAM_IDLE_SECS)
        {
            let _ = ms.client.stop_media_stream().await;
            self.media_stream = None;
        }
    }

    /// Ensure the audio+video screen-sharing session is active so iOS 27's
    /// `dtuhidd` accepts Universal HID touch/keyboard/button input.
    async fn ensure_media_stream(&mut self) -> Result<()> {
        if let Some(ref mut ms) = self.media_stream {
            ms.last_used = Instant::now();
            return Ok(());
        }
        self.ensure_tunnel().await?;
        let adapter = self.adapter.as_mut().unwrap();
        let handshake = self.handshake.as_mut().unwrap();

        let mut client = DisplayServiceClient::connect_rsd(adapter, handshake)
            .await
            .map_err(|e| {
                PhontrolError::device(
                    "display_service_unavailable",
                    format!("CoreDevice displayservice unavailable (requires iOS 27+ with DDI mounted): {e}"),
                )
            })?;
        let audio_udp = adapter.bind_udp(0).await.map_err(|e| {
            PhontrolError::device(
                "display_stream_error",
                format!("bind_udp(audio) failed: {e}"),
            )
        })?;
        let video_udp = adapter.bind_udp(0).await.map_err(|e| {
            PhontrolError::device(
                "display_stream_error",
                format!("bind_udp(video) failed: {e}"),
            )
        })?;

        let receiver_ip = adapter.host_ip().to_string();
        let sender_ip = adapter.peer_ip().to_string();
        let call_info = CallInfoBlob {
            call_id: 0,
            client_version: 1,
            device_type: "Mac17,7".into(),
            framework_version: "2205.3.1".into(),
            os_version: "25F71".into(),
            device_name: None,
            audio_device_uid: None,
        };
        let session_id = uuid_v4_random();

        let audio_call_id = format!("{session_id}").to_uppercase();
        let audio_offer = build_screen_audio_offer(&audio_call_id, &call_info).map_err(|e| {
            PhontrolError::device("display_stream_error", format!("audio offer: {e}"))
        })?;
        let audio_params = build_start_audio_parameters(
            &receiver_ip,
            audio_udp.local_port(),
            &sender_ip,
            50000,
            audio_offer,
            CLIENT_SUPPORTED_FEATURES,
            session_id,
        );
        client.start_media_stream(audio_params).await.map_err(|e| {
            PhontrolError::device(
                "display_stream_error",
                format!("audio stream start failed: {e}"),
            )
        })?;

        let video_call_id = format!("{}", uuid_v4_random()).to_uppercase();
        let ssrc = rand::random::<u32>();
        let video_offer =
            build_screen_video_offer(&video_call_id, &call_info, ssrc).map_err(|e| {
                PhontrolError::device("display_stream_error", format!("video offer: {e}"))
            })?;
        let video_params = build_start_video_parameters(
            &receiver_ip,
            video_udp.local_port(),
            &sender_ip,
            50001,
            video_offer,
            CLIENT_SUPPORTED_FEATURES,
            1,
            session_id,
        );
        client.start_media_stream(video_params).await.map_err(|e| {
            PhontrolError::device(
                "display_stream_error",
                format!("video stream start failed: {e}"),
            )
        })?;

        // Give dtuhidd ~250ms to finish authenticating HID surfaces on fresh stream start.
        tokio::time::sleep(Duration::from_millis(250)).await;
        self.media_stream = Some(ActiveMediaStream {
            client,
            _audio_udp: audio_udp,
            _video_udp: video_udp,
            last_used: Instant::now(),
        });
        Ok(())
    }

    pub async fn screenshot_png(&mut self) -> Result<Vec<u8>> {
        let coredevice_err: Option<String>;
        // 1. CoreDevice ScreenCaptureService (fastest on iOS 27+)
        match self.ensure_tunnel().await {
            Ok(()) => {
                let adapter = self.adapter.as_mut().unwrap();
                let handshake = self.handshake.as_mut().unwrap();
                match ScreenCaptureServiceClient::connect_rsd(adapter, handshake).await {
                    Ok(mut sc) => match sc.take_screenshot(None, ImageFormat::Png).await {
                        Ok(bytes) if !bytes.is_empty() => {
                            self.update_dims_from_png(&bytes);
                            return Ok(bytes);
                        }
                        Ok(_) => {
                            coredevice_err = Some("ScreenCaptureService returned empty PNG".into());
                        }
                        Err(e) => {
                            coredevice_err = Some(format!("ScreenCaptureService failed: {e}"));
                        }
                    },
                    Err(e) => {
                        coredevice_err = Some(format!("ScreenCaptureService unavailable: {e}"));
                    }
                }
                // 2. DVT ScreenshotClient fallback over tunnel
                if let Ok(mut rsc) = RemoteServerClient::connect_rsd(adapter, handshake).await
                    && let Ok(mut dvt_sc) = ScreenshotClient::new(&mut rsc).await
                    && let Ok(bytes) = dvt_sc.take_screenshot().await
                    && !bytes.is_empty()
                {
                    self.update_dims_from_png(&bytes);
                    return Ok(bytes);
                }
            }
            Err(e) => {
                coredevice_err = Some(e.message);
            }
        }
        // 3. WDA fallback over USB port 8100 (iOS 17.4–26)
        let wda = WdaClient::new(&self.provider);
        match wda.screenshot(self.wda_session_id.as_deref()).await {
            Ok(bytes) => {
                self.update_dims_from_png(&bytes);
                Ok(bytes)
            }
            Err(wda_err) => {
                if let Some(dev_err) = self.developer_mode_disabled_error("take screenshot").await {
                    return Err(dev_err);
                }
                let detail = match coredevice_err {
                    Some(cd) => format!("CoreDevice: {cd}; WDA fallback: {wda_err}"),
                    None => format!("{wda_err}"),
                };
                Err(PhontrolError::device(
                    "screenshot_failed",
                    format!("iOS screenshot failed ({detail})"),
                ))
            }
        }
    }

    fn update_dims_from_png(&mut self, png: &[u8]) {
        if let Ok(img) = image::load_from_memory(png) {
            self.screen_w = img.width() as i32;
            self.screen_h = img.height() as i32;
            if self.points_w == 0 || self.points_h == 0 {
                // Default 3x Retina scale until WDA / RAX reports exact point dimensions.
                let scale = if self.screen_w >= 1000 { 3 } else { 2 };
                self.points_w = self.screen_w / scale;
                self.points_h = self.screen_h / scale;
            }
        }
    }

    async fn ensure_screen_dims(&mut self) {
        if self.screen_w > 0 && self.screen_h > 0 {
            return;
        }
        let _ = self.screenshot_png().await;
        if self.screen_w == 0 {
            self.screen_w = 1179;
            self.screen_h = 2556;
            self.points_w = 393;
            self.points_h = 852;
        }
    }

    /// Capture UI elements + foreground app bundle ID + display dimensions.
    pub async fn observe(&mut self) -> Result<(Vec<Element>, String, i32, i32, String)> {
        self.ensure_screen_dims().await;
        let scale_x = if self.points_w > 0 {
            self.screen_w as f64 / self.points_w as f64
        } else {
            3.0
        };
        let scale_y = if self.points_h > 0 {
            self.screen_h as f64 / self.points_h as f64
        } else {
            3.0
        };

        // Path A: iOS 27+ remoteAXService over CoreDevice tunnel (zero WDA!)
        let mut coredevice_err: Option<String> = None;
        if self.is_ios27_plus() {
            match self.ensure_tunnel().await {
                Ok(()) => {
                    if self.rax.is_none() {
                        let adapter = self.adapter.as_mut().unwrap();
                        let handshake = self.handshake.as_ref().unwrap();
                        match handshake.services.get(RAX_SERVICE_NAME) {
                            Some(svc) => match adapter.connect(svc.port).await {
                                Ok(stream) => {
                                    match RaxSession::connect(Box::new(stream), 5.0).await {
                                        Ok(sess) => self.rax = Some(sess),
                                        Err(e) => {
                                            coredevice_err = Some(format!(
                                                "remoteAXService handshake failed: {e}"
                                            ));
                                        }
                                    }
                                }
                                Err(e) => {
                                    coredevice_err =
                                        Some(format!("remoteAXService connect failed: {e}"));
                                }
                            },
                            None => {
                                coredevice_err = Some(
                                    "remoteAXService not advertised in RSD (Developer Disk Image may not be mounted)"
                                        .to_string(),
                                );
                            }
                        }
                    }
                    if let Some(ref mut rax) = self.rax {
                        match rax
                            .walk_elements(scale_x, scale_y, self.screen_w, self.screen_h)
                            .await
                        {
                            Ok((els, pid)) => {
                                let bundle =
                                    self.resolve_bundle_for_pid(pid).await.unwrap_or_default();
                                return Ok((
                                    els,
                                    bundle,
                                    self.screen_w,
                                    self.screen_h,
                                    "remote_ax".to_string(),
                                ));
                            }
                            Err(e) => {
                                coredevice_err = Some(format!("remoteAXService walk failed: {e}"));
                                self.rax = None;
                            }
                        }
                    }
                }
                Err(e) => {
                    coredevice_err = Some(e.message);
                }
            }
        }

        // Path B: WDA over USB port 8100 (iOS 17.4–26 or fallback)
        let mut wda = WdaClient::new(&self.provider);
        if self.wda_session_id.is_none()
            && let Ok(sid) = wda.start_session(None).await
        {
            self.wda_session_id = Some(sid);
        }
        if let Ok(ws) = wda.window_size(self.wda_session_id.as_deref()).await {
            let pw = ws["width"].as_i64().unwrap_or(0) as i32;
            let ph = ws["height"].as_i64().unwrap_or(0) as i32;
            if pw > 0 && ph > 0 {
                self.points_w = pw;
                self.points_h = ph;
            }
        }
        let xml = match wda.source(self.wda_session_id.as_deref()).await {
            Ok(xml) => xml,
            Err(wda_err) => {
                if let Some(dev_err) = self.developer_mode_disabled_error("read UI tree").await {
                    return Err(dev_err);
                }
                let detail = match coredevice_err {
                    Some(cd) => format!("CoreDevice: {cd}; WDA fallback: {wda_err}"),
                    None => format!("WDA: {wda_err}"),
                };
                return Err(PhontrolError::device(
                    "ios_tree_unavailable",
                    format!(
                        "Unable to read iOS UI tree ({detail}). On iOS 17–26, start WebDriverAgent on the device; on iOS 27+, enable Developer Mode and mount Developer Disk Image."
                    ),
                ));
            }
        };
        let sx = if self.points_w > 0 {
            self.screen_w as f64 / self.points_w as f64
        } else {
            3.0
        };
        let sy = if self.points_h > 0 {
            self.screen_h as f64 / self.points_h as f64
        } else {
            3.0
        };
        let (els, bundle) = parse_wda_source_xml(&xml, sx, sy, self.screen_w, self.screen_h)?;
        Ok((els, bundle, self.screen_w, self.screen_h, "wda".to_string()))
    }

    async fn resolve_bundle_for_pid(&mut self, pid: i32) -> Option<String> {
        if pid <= 0 {
            return None;
        }
        let adapter = self.adapter.as_mut()?;
        let handshake = self.handshake.as_mut()?;
        let mut app_svc = AppServiceClient::connect_rsd(adapter, handshake)
            .await
            .ok()?;
        let procs = app_svc.list_processes().await.ok()?;
        let proc = procs.into_iter().find(|p| p.pid as i32 == pid)?;
        let exe_url = proc.executable_url?.relative;
        let apps = app_svc
            .list_apps(true, true, true, false, false)
            .await
            .ok()?;
        for a in apps {
            if !a.path.is_empty() && exe_url.contains(&a.path) {
                return Some(a.bundle_identifier);
            }
        }
        exe_url.rsplit('/').next().map(ToString::to_string)
    }

    pub async fn tap_pixels(&mut self, x: i32, y: i32) -> Result<()> {
        self.ensure_screen_dims().await;
        if self.is_ios27_plus() && self.ensure_media_stream().await.is_ok() {
            let (nx, ny) = pixel_to_hid_norm(x, y, self.screen_w, self.screen_h);
            let adapter = self.adapter.as_mut().unwrap();
            let handshake = self.handshake.as_mut().unwrap();
            let mut hid = UniversalHidServiceClient::connect_rsd(adapter, handshake)
                .await
                .map_err(|e| {
                    PhontrolError::device("hid_error", format!("HID connect failed: {e}"))
                })?;
            let t1 = self.hid_timestamp();
            hid.send_touchscreen(TOUCHSCREEN_STATE_CONTACT, nx, ny, Some(t1))
                .await
                .map_err(|e| {
                    PhontrolError::device("hid_error", format!("HID touch down failed: {e}"))
                })?;
            tokio::time::sleep(Duration::from_millis(45)).await;
            let t2 = self.hid_timestamp();
            hid.send_touchscreen(TOUCHSCREEN_STATE_RELEASE, nx, ny, Some(t2))
                .await
                .map_err(|e| {
                    PhontrolError::device("hid_error", format!("HID touch up failed: {e}"))
                })?;
            return Ok(());
        }
        let (px, py) = self.pixels_to_points(x, y);
        let wda = WdaClient::new(&self.provider);
        wda.tap(Some(px), Some(py), None, self.wda_session_id.as_deref())
            .await
            .map_err(|e| PhontrolError::device("wda_error", format!("WDA tap failed: {e}")))
    }

    pub async fn long_press_pixels(&mut self, x: i32, y: i32, duration_ms: u32) -> Result<()> {
        self.ensure_screen_dims().await;
        if self.is_ios27_plus() && self.ensure_media_stream().await.is_ok() {
            let (nx, ny) = pixel_to_hid_norm(x, y, self.screen_w, self.screen_h);
            let adapter = self.adapter.as_mut().unwrap();
            let handshake = self.handshake.as_mut().unwrap();
            let mut hid = UniversalHidServiceClient::connect_rsd(adapter, handshake)
                .await
                .map_err(|e| {
                    PhontrolError::device("hid_error", format!("HID connect failed: {e}"))
                })?;
            let t1 = self.hid_timestamp();
            hid.send_touchscreen(TOUCHSCREEN_STATE_CONTACT, nx, ny, Some(t1))
                .await
                .map_err(|e| {
                    PhontrolError::device("hid_error", format!("HID hold down failed: {e}"))
                })?;
            tokio::time::sleep(Duration::from_millis(u64::from(
                duration_ms.clamp(50, 30_000),
            )))
            .await;
            let t2 = self.hid_timestamp();
            hid.send_touchscreen(TOUCHSCREEN_STATE_RELEASE, nx, ny, Some(t2))
                .await
                .map_err(|e| {
                    PhontrolError::device("hid_error", format!("HID hold up failed: {e}"))
                })?;
            return Ok(());
        }
        let (px, py) = self.pixels_to_points(x, y);
        let wda = WdaClient::new(&self.provider);
        wda.touch_and_hold(
            (duration_ms as f64) / 1000.0,
            Some(px),
            Some(py),
            None,
            self.wda_session_id.as_deref(),
        )
        .await
        .map_err(|e| PhontrolError::device("wda_error", format!("WDA hold failed: {e}")))
    }

    pub async fn swipe_pixels(
        &mut self,
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        duration_ms: u32,
    ) -> Result<()> {
        self.ensure_screen_dims().await;
        if self.is_ios27_plus() && self.ensure_media_stream().await.is_ok() {
            let (nx1, ny1) = pixel_to_hid_norm(x1, y1, self.screen_w, self.screen_h);
            let (nx2, ny2) = pixel_to_hid_norm(x2, y2, self.screen_w, self.screen_h);
            let steps = ((duration_ms / 16).clamp(8, 45)) as usize;
            let step_delay = Duration::from_millis((u64::from(duration_ms) / steps as u64).max(8));
            let adapter = self.adapter.as_mut().unwrap();
            let handshake = self.handshake.as_mut().unwrap();
            let mut hid = UniversalHidServiceClient::connect_rsd(adapter, handshake)
                .await
                .map_err(|e| {
                    PhontrolError::device("hid_error", format!("HID connect failed: {e}"))
                })?;
            for i in 0..=steps {
                let t = (i as f64) / (steps as f64);
                let cx = (nx1 as f64 + (nx2 as f64 - nx1 as f64) * t).round() as u16;
                let cy = (ny1 as f64 + (ny2 as f64 - ny1 as f64) * t).round() as u16;
                let ts = self.hid_timestamp();
                hid.send_touchscreen(TOUCHSCREEN_STATE_CONTACT, cx, cy, Some(ts))
                    .await
                    .map_err(|e| {
                        PhontrolError::device("hid_error", format!("HID swipe failed: {e}"))
                    })?;
                tokio::time::sleep(step_delay).await;
            }
            let ts = self.hid_timestamp();
            hid.send_touchscreen(TOUCHSCREEN_STATE_RELEASE, nx2, ny2, Some(ts))
                .await
                .map_err(|e| {
                    PhontrolError::device("hid_error", format!("HID swipe release failed: {e}"))
                })?;
            return Ok(());
        }
        let (px1, py1) = self.pixels_to_points(x1, y1);
        let (px2, py2) = self.pixels_to_points(x2, y2);
        let wda = WdaClient::new(&self.provider);
        wda.swipe(
            px1.round() as i64,
            py1.round() as i64,
            px2.round() as i64,
            py2.round() as i64,
            (duration_ms as f64) / 1000.0,
            self.wda_session_id.as_deref(),
        )
        .await
        .map_err(|e| PhontrolError::device("wda_error", format!("WDA swipe failed: {e}")))
    }

    pub async fn key(&mut self, name: &str) -> Result<()> {
        let low = name.trim().to_ascii_lowercase();
        if low == "back" {
            self.ensure_screen_dims().await;
            let y = self.screen_h / 2;
            return self
                .swipe_pixels(8, y, (self.screen_w as f64 * 0.72) as i32, y, 240)
                .await;
        }
        if self.is_ios27_plus() && self.ensure_media_stream().await.is_ok() {
            let adapter = self.adapter.as_mut().unwrap();
            let handshake = self.handshake.as_mut().unwrap();
            let mut indigo = IndigoHidClient::connect_rsd(adapter, handshake)
                .await
                .map_err(|e| {
                    PhontrolError::device("hid_error", format!("Indigo HID failed: {e}"))
                })?;
            let button = match low.as_str() {
                "home" => Some((0x0Cu64, 0x40u64, 80u64)),
                "power" | "lock" | "sleep" => Some((0x0C, 0x30, 180)),
                "volup" | "volume-up" => Some((0x0C, 0xE9, 80)),
                "voldown" | "volume-down" => Some((0x0C, 0xEA, 80)),
                _ => None,
            };
            if let Some((page, code, hold_ms)) = button {
                indigo
                    .send_button(page, code, ButtonState::Down)
                    .await
                    .map_err(|e| {
                        PhontrolError::device("hid_error", format!("Button down failed: {e}"))
                    })?;
                tokio::time::sleep(Duration::from_millis(hold_ms)).await;
                indigo
                    .send_button(page, code, ButtonState::Up)
                    .await
                    .map_err(|e| {
                        PhontrolError::device("hid_error", format!("Button up failed: {e}"))
                    })?;
                return Ok(());
            }
            let keycode = match low.as_str() {
                "enter" | "return" => Some(0x28u64),
                "del" | "backspace" => Some(0x2A),
                "tab" => Some(0x2B),
                "esc" | "escape" => Some(0x29),
                _ => None,
            };
            if let Some(kc) = keycode {
                indigo
                    .send_keyboard(kc, ButtonState::Down)
                    .await
                    .map_err(|e| {
                        PhontrolError::device("hid_error", format!("Key down failed: {e}"))
                    })?;
                tokio::time::sleep(Duration::from_millis(35)).await;
                indigo
                    .send_keyboard(kc, ButtonState::Up)
                    .await
                    .map_err(|e| {
                        PhontrolError::device("hid_error", format!("Key up failed: {e}"))
                    })?;
                return Ok(());
            }
            return Err(PhontrolError::validation(
                "unsupported_ios_key",
                format!(
                    "Unsupported iOS key {name:?}; use home, back, enter, del, tab, esc, power, volup, or voldown."
                ),
            ));
        }

        let wda = WdaClient::new(&self.provider);
        match low.as_str() {
            "home" => wda
                .press_button("home", self.wda_session_id.as_deref())
                .await
                .map_err(|e| PhontrolError::device("wda_error", format!("WDA home failed: {e}"))),
            "volup" => wda
                .press_button("volumeUp", self.wda_session_id.as_deref())
                .await
                .map_err(|e| PhontrolError::device("wda_error", format!("WDA volup failed: {e}"))),
            "voldown" => wda
                .press_button("volumeDown", self.wda_session_id.as_deref())
                .await
                .map_err(|e| {
                    PhontrolError::device("wda_error", format!("WDA voldown failed: {e}"))
                }),
            "enter" => wda
                .send_keys("\n", self.wda_session_id.as_deref())
                .await
                .map_err(|e| PhontrolError::device("wda_error", format!("WDA enter failed: {e}"))),
            "del" => wda
                .send_keys("\u{0008}", self.wda_session_id.as_deref())
                .await
                .map_err(|e| PhontrolError::device("wda_error", format!("WDA del failed: {e}"))),
            _ => Err(PhontrolError::validation(
                "unsupported_ios_key",
                format!("Unsupported iOS key {name:?}."),
            )),
        }
    }

    pub async fn type_text(&mut self, text: &str, clear: bool, enter: bool) -> Result<String> {
        if self.is_ios27_plus() && self.ensure_media_stream().await.is_ok() {
            // Save clipboard -> set text -> optional Cmd+A+Backspace -> Cmd+V -> optional Enter -> restore clipboard
            let prev_clip = self.clipboard_get().await.ok();
            self.clipboard_set(text).await?;

            let adapter = self.adapter.as_mut().unwrap();
            let handshake = self.handshake.as_mut().unwrap();
            let mut hid = UniversalHidServiceClient::connect_rsd(adapter, handshake)
                .await
                .map_err(|e| {
                    PhontrolError::device("hid_error", format!("HID connect failed: {e}"))
                })?;
            let mut kbd = hid.create_main_keyboard().await.map_err(|e| {
                PhontrolError::device(
                    "hid_error",
                    format!("Failed creating virtual keyboard: {e:?}"),
                )
            })?;

            // HID usages: Left GUI (Cmd) = 0xE3, 'a' = 0x04, 'v' = 0x19, Backspace = 0x2A, Return = 0x28
            let cmd = KeyboardUsage::new(0xE3).unwrap();
            if clear {
                let a_key = KeyboardUsage::new(0x04).unwrap();
                let bs = KeyboardUsage::new(0x2A).unwrap();
                let _ = hid.set_main_keyboard_usages(&mut kbd, [cmd, a_key]).await;
                tokio::time::sleep(Duration::from_millis(35)).await;
                let _ = hid
                    .set_main_keyboard_usages(&mut kbd, std::iter::empty())
                    .await;
                tokio::time::sleep(Duration::from_millis(35)).await;
                let _ = hid.set_main_keyboard_usages(&mut kbd, [bs]).await;
                tokio::time::sleep(Duration::from_millis(35)).await;
                let _ = hid
                    .set_main_keyboard_usages(&mut kbd, std::iter::empty())
                    .await;
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            let v_key = KeyboardUsage::new(0x19).unwrap();
            let _ = hid.set_main_keyboard_usages(&mut kbd, [cmd, v_key]).await;
            tokio::time::sleep(Duration::from_millis(40)).await;
            let _ = hid
                .set_main_keyboard_usages(&mut kbd, std::iter::empty())
                .await;
            tokio::time::sleep(Duration::from_millis(220)).await;
            if enter {
                let ret = KeyboardUsage::new(0x28).unwrap();
                let _ = hid.set_main_keyboard_usages(&mut kbd, [ret]).await;
                tokio::time::sleep(Duration::from_millis(35)).await;
                let _ = hid
                    .set_main_keyboard_usages(&mut kbd, std::iter::empty())
                    .await;
            }
            let _ = hid.remove_main_keyboard(&mut kbd).await;

            // Restore user's original clipboard after paste has settled
            if let Some(prev) = prev_clip {
                let _ = self.clipboard_set(&prev).await;
            }
            return Ok("coredevice_paste".to_string());
        }

        let wda = WdaClient::new(&self.provider);
        let payload = if enter {
            format!("{text}\n")
        } else {
            text.to_string()
        };
        wda.send_keys(&payload, self.wda_session_id.as_deref())
            .await
            .map_err(|e| {
                PhontrolError::device("wda_error", format!("WDA send_keys failed: {e}"))
            })?;
        Ok("wda_keys".to_string())
    }

    pub async fn clipboard_get(&mut self) -> Result<String> {
        self.ensure_tunnel().await?;
        let adapter = self.adapter.as_mut().unwrap();
        let handshake = self.handshake.as_mut().unwrap();
        let mut pb = PasteboardServiceClient::connect_rsd(adapter, handshake)
            .await
            .map_err(|e| {
                PhontrolError::device("clipboard_error", format!("Pasteboard connect failed: {e}"))
            })?;
        let snap = pb
            .get(idevice::core_device::GENERAL_PASTEBOARD)
            .await
            .map_err(|e| {
                PhontrolError::device("clipboard_error", format!("Pasteboard read failed: {e}"))
            })?;
        Ok(snap.text().unwrap_or_default().to_string())
    }

    pub async fn clipboard_set(&mut self, text: &str) -> Result<()> {
        self.ensure_tunnel().await?;
        let adapter = self.adapter.as_mut().unwrap();
        let handshake = self.handshake.as_mut().unwrap();
        // Send SET with non-null `sourceMetadata` so iOS marks the paste `localOnly`
        // and does NOT overwrite the host Mac/iPad clipboard via Universal Clipboard.
        if let Some(svc) = handshake
            .services
            .get("com.apple.coredevice.pasteboardservice")
            && let Ok(stream) = adapter.connect(svc.port).await
            && let Ok(mut xpc) =
                idevice::RemoteXpcClient::new(Box::new(stream) as Box<dyn ReadWrite>).await
            && xpc.do_handshake().await.is_ok()
        {
            use idevice::xpc::{Dictionary, XPCObject};
            let mut data = Dictionary::new();
            for uti in ["public.utf8-plain-text", "public.plain-text", "public.text"] {
                let mut entry = Dictionary::new();
                entry.insert("data".into(), XPCObject::Data(text.as_bytes().to_vec()));
                data.insert(uti.into(), XPCObject::Dictionary(entry));
            }
            let mut item = Dictionary::new();
            item.insert(
                "types".into(),
                XPCObject::Array(vec![
                    XPCObject::String("public.utf8-plain-text".into()),
                    XPCObject::String("public.plain-text".into()),
                    XPCObject::String("public.text".into()),
                ]),
            );
            item.insert("data".into(), XPCObject::Dictionary(data));

            let mut src_meta = Dictionary::new();
            src_meta.insert("nonce".into(), XPCObject::Uuid(uuid_v4_random()));
            src_meta.insert(
                "pasteboardName".into(),
                XPCObject::String(idevice::core_device::GENERAL_PASTEBOARD.into()),
            );
            src_meta.insert("changeCount".into(), XPCObject::Int64(0));

            let mut msg = Dictionary::new();
            msg.insert("command".into(), XPCObject::String("SET".into()));
            msg.insert(
                "pasteboardName".into(),
                XPCObject::String(idevice::core_device::GENERAL_PASTEBOARD.into()),
            );
            msg.insert(
                "items".into(),
                XPCObject::Array(vec![XPCObject::Dictionary(item)]),
            );
            msg.insert("sourceMetadata".into(), XPCObject::Dictionary(src_meta));

            if xpc
                .send_object(XPCObject::Dictionary(msg), true)
                .await
                .is_ok()
                && xpc.recv().await.is_ok()
            {
                return Ok(());
            }
        }
        let mut pb = PasteboardServiceClient::connect_rsd(adapter, handshake)
            .await
            .map_err(|e| {
                PhontrolError::device("clipboard_error", format!("Pasteboard connect failed: {e}"))
            })?;
        pb.set_text(text, idevice::core_device::GENERAL_PASTEBOARD)
            .await
            .map_err(|e| {
                PhontrolError::device("clipboard_error", format!("Pasteboard write failed: {e}"))
            })
    }

    pub async fn app_list(&mut self, user_only: bool) -> Result<Vec<String>> {
        if self.ensure_tunnel().await.is_ok() {
            let adapter = self.adapter.as_mut().unwrap();
            let handshake = self.handshake.as_mut().unwrap();
            if let Ok(mut app_svc) = AppServiceClient::connect_rsd(adapter, handshake).await
                && let Ok(apps) = app_svc
                    .list_apps(true, !user_only, !user_only, false, false)
                    .await
            {
                let mut out: Vec<String> = apps
                    .into_iter()
                    .filter(|a| !user_only || a.is_removable)
                    .map(|a| a.bundle_identifier)
                    .collect();
                out.sort();
                out.dedup();
                return Ok(out);
            }
        }
        let mut inst = InstallationProxyClient::connect(&self.provider)
            .await
            .map_err(|e| {
                PhontrolError::device("app_list_failed", format!("installation_proxy failed: {e}"))
            })?;
        let app_type = if user_only { Some("User") } else { None };
        let map = inst.get_apps(app_type, None).await.map_err(|e| {
            PhontrolError::device("app_list_failed", format!("get_apps failed: {e}"))
        })?;
        let mut out: Vec<String> = map.into_keys().collect();
        out.sort();
        Ok(out)
    }

    pub async fn app_launch(&mut self, bundle_id: &str) -> Result<Value> {
        if self.ensure_tunnel().await.is_ok() {
            let adapter = self.adapter.as_mut().unwrap();
            let handshake = self.handshake.as_mut().unwrap();
            if let Ok(mut app_svc) = AppServiceClient::connect_rsd(adapter, handshake).await {
                let res = app_svc
                    .launch_application(bundle_id, &[], false, false, None, None, None)
                    .await
                    .map_err(|e| {
                        PhontrolError::device(
                            "app_launch_failed",
                            format!("CoreDevice launch {bundle_id} failed: {e}"),
                        )
                    })?;
                return Ok(json!({ "bundle_id": bundle_id, "pid": res.pid }));
            }
        }
        let wda = WdaClient::new(&self.provider);
        wda.launch_app(bundle_id, None, None, self.wda_session_id.as_deref())
            .await
            .map_err(|e| {
                PhontrolError::device("app_launch_failed", format!("WDA launch failed: {e}"))
            })?;
        Ok(json!({ "bundle_id": bundle_id }))
    }

    pub async fn app_stop(&mut self, bundle_id: &str) -> Result<Value> {
        if self.ensure_tunnel().await.is_ok() {
            let adapter = self.adapter.as_mut().unwrap();
            let handshake = self.handshake.as_mut().unwrap();
            if let Ok(mut app_svc) = AppServiceClient::connect_rsd(adapter, handshake).await
                && let Ok(apps) = app_svc.list_apps(true, true, true, false, false).await
                && let Some(target) = apps.into_iter().find(|a| a.bundle_identifier == bundle_id)
                && let Ok(procs) = app_svc.list_processes().await
            {
                let mut killed = 0usize;
                for p in procs {
                    if let Some(ref u) = p.executable_url
                        && !target.path.is_empty()
                        && u.relative.contains(&target.path)
                        && app_svc.send_signal(p.pid, 9).await.is_ok()
                    {
                        killed += 1;
                    }
                }
                return Ok(json!({ "bundle_id": bundle_id, "killed": killed }));
            }
        }
        let wda = WdaClient::new(&self.provider);
        let _ = wda
            .terminate_app(bundle_id, self.wda_session_id.as_deref())
            .await;
        Ok(json!({ "bundle_id": bundle_id, "stopped": true }))
    }

    pub async fn open_uri(&mut self, uri: &str, bundle_id: Option<&str>) -> Result<Value> {
        let target_bundle = bundle_id.unwrap_or("com.apple.mobilesafari");
        if self.ensure_tunnel().await.is_ok() {
            let adapter = self.adapter.as_mut().unwrap();
            let handshake = self.handshake.as_mut().unwrap();
            if let Ok(mut app_svc) = AppServiceClient::connect_rsd(adapter, handshake).await {
                let mut opts = plist::Dictionary::new();
                opts.insert("payloadURL".into(), plist::Value::String(uri.to_string()));
                let res = app_svc
                    .launch_application(target_bundle, &[], false, false, None, Some(opts), None)
                    .await
                    .map_err(|e| {
                        PhontrolError::device(
                            "open_uri_failed",
                            format!("CoreDevice open URI failed: {e}"),
                        )
                    })?;
                return Ok(json!({ "uri": uri, "bundle_id": target_bundle, "pid": res.pid }));
            }
        }
        Err(PhontrolError::device(
            "open_uri_failed",
            "Unable to open URI on iOS device (CoreDevice tunnel unavailable).",
        ))
    }

    pub async fn battery(&self) -> Result<Value> {
        let mut mux = UsbmuxdConnection::default().await.map_err(|e| {
            PhontrolError::device("usbmuxd_unavailable", format!("usbmuxd failed: {e}"))
        })?;
        let pair_rec = mux.get_pair_record(&self.udid).await.map_err(|e| {
            PhontrolError::device(
                "pair_record_missing",
                format!("Trust this computer on your iPhone: {e}"),
            )
        })?;
        let mut lc = LockdownClient::connect(&self.provider).await.map_err(|e| {
            PhontrolError::device("lockdown_error", format!("Lockdown connect failed: {e}"))
        })?;
        lc.start_session(&pair_rec).await.map_err(|e| {
            PhontrolError::device("lockdown_error", format!("Lockdown session failed: {e}"))
        })?;
        let level = lc
            .get_value(
                Some("BatteryCurrentCapacity"),
                Some("com.apple.mobile.battery"),
            )
            .await
            .ok()
            .and_then(|v| v.as_unsigned_integer());
        let charging = lc
            .get_value(Some("BatteryIsCharging"), Some("com.apple.mobile.battery"))
            .await
            .ok()
            .and_then(|v| v.as_boolean());
        Ok(json!({
            "level": level,
            "charging": charging,
            "platform": "ios",
        }))
    }

    pub async fn net_status(&mut self) -> Result<Value> {
        let mut wifi_ip: Option<String> = None;
        if let Ok(mut mux) = UsbmuxdConnection::default().await
            && let Ok(pair_rec) = mux.get_pair_record(&self.udid).await
            && let Ok(mut lc) = LockdownClient::connect(&self.provider).await
            && lc.start_session(&pair_rec).await.is_ok()
            && let Ok(v) = lc.get_value(Some("WiFiAddress"), None).await
            && let Some(s) = v.as_string()
            && s.parse::<std::net::Ipv4Addr>().is_ok()
        {
            wifi_ip = Some(s.to_string());
        }

        let mut vpn_active = false;
        let mut vpn_pkg: Option<String> = None;
        let mut vpn_interface: Option<String> = None;
        let mut interfaces: Vec<String> = Vec::new();

        if self.ensure_tunnel().await.is_ok() {
            let adapter = self.adapter.as_mut().unwrap();
            let handshake = self.handshake.as_mut().unwrap();
            if let Ok(mut rsc) = RemoteServerClient::connect_rsd(adapter, handshake).await
                && let Ok(mut di) = idevice::dvt::device_info::DeviceInfoClient::new(&mut rsc).await
                && let Ok(net_info) = di.network_information().await
            {
                for (k, v) in &net_info {
                    let iface = k.trim().to_string();
                    let label = v.as_string().unwrap_or("").trim().to_string();
                    interfaces.push(if label.is_empty() {
                        iface.clone()
                    } else {
                        format!("{iface}:{label}")
                    });
                    let low_k = iface.to_ascii_lowercase();
                    let low_v = label.to_ascii_lowercase();
                    if low_k.starts_with("ipsec")
                        || low_k.starts_with("ppp")
                        || low_v.contains("vpn")
                    {
                        vpn_active = true;
                        vpn_interface = Some(iface);
                    }
                }
            }
            // Best-effort inspect running processes for an active NetworkExtension VPN tunnel.
            if let Ok(mut app_svc) = AppServiceClient::connect_rsd(adapter, handshake).await
                && let Ok(procs) = app_svc.list_processes().await
            {
                for p in procs {
                    let Some(ref u) = p.executable_url else {
                        continue;
                    };
                    let low = u.relative.to_ascii_lowercase();
                    if low.contains("packet-tunnel")
                        || low.contains("packettunnel")
                        || low.contains("vpn") && low.contains(".appex")
                    {
                        vpn_active = true;
                        if vpn_pkg.is_none() {
                            vpn_pkg = u
                                .relative
                                .rsplit('/')
                                .next()
                                .filter(|s| !s.is_empty())
                                .map(ToString::to_string);
                        }
                    }
                }
            }
        }

        Ok(json!({
            "platform": "ios",
            "wifi_ip": wifi_ip,
            "vpn_active": vpn_active,
            "vpn_pkg": vpn_pkg,
            "vpn_session": Value::Null,
            "vpn_region": Value::Null,
            "vpn_interface": vpn_interface,
            "interfaces": interfaces,
        }))
    }

    pub async fn shutdown(&mut self) {
        if let Some(ref mut rax) = self.rax {
            rax.close().await;
        }
        self.rax = None;
        if let Some(ref mut ms) = self.media_stream {
            let _ = ms.client.stop_media_stream().await;
        }
        self.media_stream = None;
    }

    fn pixels_to_points(&self, x: i32, y: i32) -> (f64, f64) {
        if self.screen_w > 0 && self.points_w > 0 {
            let px = (x as f64) * (self.points_w as f64) / (self.screen_w as f64);
            let py = (y as f64) * (self.points_h as f64) / (self.screen_h as f64);
            (px, py)
        } else {
            (x as f64 / 3.0, y as f64 / 3.0)
        }
    }
}

fn uuid_v4_random() -> uuid::Uuid {
    uuid::Uuid::new_v4()
}

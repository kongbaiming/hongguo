//! M1 真实上游自检（`hongguo.exe --api-probe [query]`）。
//!
//! 在创建窗口之前同步运行：打开数据目录 → 复用或注册匿名设备身份 → 依次调用
//! 搜索 / 选集 / 详情 / 最新上架 / 榜单 / 播放模型，逐项打印耗时与摘要。
//! 只打印匿名设备标识，不打印任何签名头或带签名的完整 URL。

use hg_api::Upstream;
use std::time::Instant;

const DEFAULT_QUERY: &str = "总裁";

struct Report {
    failures: u32,
}

impl Report {
    fn step<T>(&mut self, name: &str, started: Instant, result: Result<T, hg_api::ApiError>, show: impl FnOnce(&T)) -> Option<T> {
        let elapsed = started.elapsed().as_millis();
        match result {
            Ok(v) => {
                println!("[m1] {name}: OK ({elapsed} ms)");
                show(&v);
                Some(v)
            }
            Err(e) => {
                println!("[m1] {name}: FAIL ({elapsed} ms) {e}");
                self.failures += 1;
                None
            }
        }
    }
}

fn url_summary(url: &str) -> String {
    let base = url.split('?').next().unwrap_or("");
    match base.find("://") {
        Some(i) => {
            let rest = &base[i + 3..];
            let host_end = rest.find('/').unwrap_or(rest.len());
            let host = &rest[..host_end];
            let path = if host_end < rest.len() { &rest[host_end..] } else { "/" };
            format!("https://{host}{path}?<signed>")
        }
        None => "<empty>".into(),
    }
}

fn truncate(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push('…');
    }
    out
}

/// 运行自检，返回进程退出码（0 = 全部通过）。
pub fn run(query: Option<String>) -> i32 {
    let query = query.unwrap_or_else(|| DEFAULT_QUERY.to_string());
    let total = Instant::now();
    let mut report = Report { failures: 0 };

    let t = Instant::now();
    let upstream = match Upstream::open_default() {
        Ok(u) => {
            println!("[m1] data-dir: {} (open {} ms)", u.data_dir().display(), t.elapsed().as_millis());
            u
        }
        Err(e) => {
            println!("[m1] data-dir: FAIL {e}");
            return 1;
        }
    };
    let identity_path = upstream.store().path(hg_store::DEVICE_IDENTITY_FILE);
    let had_file = upstream.store().load_device_identity().is_some();
    println!("[m1] identity-file: {} (exists={had_file})", identity_path.display());

    let t = Instant::now();
    let identity = report.step("identity", t, upstream.identity(), |id| {
        println!(
            "[m1]   device_id={} iid={} cdid={} source={}",
            id.device_id,
            id.iid,
            id.cdid,
            if had_file { "file" } else { "registered" }
        );
    });
    let Some(_) = identity else {
        println!("[m1] probe aborted: 无法取得匿名设备身份");
        return 1;
    };
    println!("[m1] identity-file-after: exists={}", identity_path.is_file());

    // 搜索
    let t = Instant::now();
    let search = report.step("search", t, upstream.search(&query, 0), |page| {
        println!("[m1]   query={query:?} items={} has_more={} next_offset={}", page.items.len(), page.has_more, page.next_offset);
        for (i, it) in page.items.iter().take(4).enumerate() {
            println!(
                "[m1]   {} series={} title={:?} eps={} actors={:?} tags={:?}",
                i + 1,
                it.series_id,
                truncate(&it.title, 24),
                it.episode_count,
                it.actors.iter().take(2).cloned().collect::<Vec<_>>(),
                it.tags.iter().take(3).cloned().collect::<Vec<_>>()
            );
        }
    });

    let first_series = search.as_ref().and_then(|p| p.items.first().cloned());

    // 选集 + 详情
    let mut first_vid: Option<String> = None;
    if let Some(item) = first_series.as_ref() {
        let t = Instant::now();
        let episodes = report.step("episodes", t, upstream.episodes(&item.series_id), |detail| {
            println!(
                "[m1]   series={} title={:?} total={} status={:?} episodes={} tags={:?} actors={}",
                detail.meta.series_id,
                truncate(&detail.meta.title, 24),
                detail.meta.episode_count,
                detail.meta.status,
                detail.episodes.len(),
                detail.meta.tags.iter().take(4).cloned().collect::<Vec<_>>(),
                detail.meta.actors.len()
            );
            if let Some(ep) = detail.episodes.first() {
                println!(
                    "[m1]   ep1 index={} vid={} title={:?} duration={}s cover={}",
                    ep.index,
                    ep.vid,
                    truncate(&ep.title, 20),
                    ep.duration,
                    if ep.cover.is_empty() { "none" } else { "ok" }
                );
                let last = detail.episodes.last().unwrap();
                println!("[m1]   epN index={} vid={}", last.index, last.vid);
            }
        });
        first_vid = episodes.as_ref().and_then(|d| d.episodes.first()).map(|e| e.vid.clone());

        let t = Instant::now();
        report.step("video_detail", t, upstream.video_detail(&item.series_id), |meta| {
            println!(
                "[m1]   title={:?} total={} status={:?} play_count={} tags={:?} actors={:?}",
                truncate(&meta.title, 24),
                meta.episode_count,
                meta.status,
                meta.play_count,
                meta.tags.iter().take(4).cloned().collect::<Vec<_>>(),
                meta.actors.iter().take(2).map(|a| a.name.clone()).collect::<Vec<_>>()
            );
        });
    } else {
        println!("[m1] episodes/video_detail: SKIP（搜索无结果）");
    }

    // 最新上架
    let t = Instant::now();
    report.step("latest", t, upstream.latest("short_play", 0, &[]), |page| {
        println!("[m1]   items={} has_more={} next_offset={}", page.items.len(), page.has_more, page.next_offset);
        for (i, it) in page.items.iter().take(3).enumerate() {
            println!("[m1]   {} series={} title={:?} eps={} today={}", i + 1, it.series_id, truncate(&it.title, 24), it.episode_count, it.today);
        }
    });

    // 榜单
    let t = Instant::now();
    report.step("rank", t, upstream.rank("recommend", 10), |items| {
        println!("[m1]   items={}", items.len());
        for it in items.iter().take(3) {
            println!("[m1]   #{} series={} title={:?} score={:?} play_count={}", it.rank, it.series_id, truncate(&it.title, 24), it.score, it.play_count);
        }
    });

    // 播放模型
    let vid = first_vid.clone();
    match vid {
        Some(vid) => {
            let t = Instant::now();
            report.step("video_model", t, upstream.video_model(&vid), |info| {
                println!("[m1]   video_id={} duration={:.1}s tracks={}", info.video_id, info.duration, info.tracks.len());
                for tr in info.tracks.iter().take(6) {
                    println!(
                        "[m1]   track {}x{} quality={} definition={} codec={} bitrate={} size={} encrypt={} kid={} main={}",
                        tr.width,
                        tr.height,
                        tr.quality,
                        tr.definition,
                        tr.codec_type,
                        tr.bitrate,
                        tr.size,
                        tr.encrypt,
                        if tr.kid.is_empty() { "none" } else { "yes" },
                        url_summary(&tr.main_url)
                    );
                }
            });
        }
        None => {
            println!("[m1] video_model: SKIP（没有可用的 video_id）");
            report.failures += 1;
        }
    }

    println!("[m1] probe finished: failures={} total={} ms", report.failures, total.elapsed().as_millis());
    if report.failures == 0 { 0 } else { 1 }
}


/// M2 媒体链路自检（`hongguo.exe --media-probe [series_id]`）：
/// 上游取首集播放模型 → 下载密文 MP4 → spade 解包 + CENC 解密 → FFmpeg 动态库解码抽样 → 音轨解码。
/// 只打印进度与统计，不打印签名 URL 或内容密钥。
pub fn media_probe(series_id: Option<String>) -> i32 {
    use std::time::Instant;
    let total = Instant::now();
    let upstream = match Upstream::open_default() {
        Ok(u) => u,
        Err(e) => {
            println!("[m2] upstream: FAIL {e}");
            return 1;
        }
    };
    let sid = match series_id {
        Some(s) if !s.trim().is_empty() => s,
        _ => {
            match upstream.search("总裁", 0) {
                Ok(page) => match page.items.first() {
                    Some(it) => it.series_id.clone(),
                    None => {
                        println!("[m2] search: 无结果");
                        return 1;
                    }
                },
                Err(e) => {
                    println!("[m2] search: FAIL {e}");
                    return 1;
                }
            }
        }
    };
    let t = Instant::now();
    let detail = match upstream.episodes(&sid) {
        Ok(d) => d,
        Err(e) => {
            println!("[m2] episodes: FAIL {e}");
            return 1;
        }
    };
    let Some(ep) = detail.episodes.iter().min_by_key(|e| e.index).cloned() else {
        println!("[m2] episodes: 空");
        return 1;
    };
    println!(
        "[m2] episodes: OK ({} ms) title={:?} ep1={} vid={} total={}",
        t.elapsed().as_millis(),
        truncate(&detail.meta.title, 24),
        ep.index,
        ep.vid,
        detail.episodes.len()
    );
    let t = Instant::now();
    let model = match upstream.video_model(&ep.vid) {
        Ok(m) => m,
        Err(e) => {
            println!("[m2] video_model: FAIL {e}");
            return 1;
        }
    };
    println!(
        "[m2] video_model: OK ({} ms) duration={:.1}s tracks={}",
        t.elapsed().as_millis(),
        model.duration,
        model.tracks.len()
    );
    let Some(track) = model.tracks.iter().filter(|t| !t.main_url.is_empty()).max_by_key(|t| (t.height, t.bitrate)) else {
        println!("[m2] video_model: 无可用轨道");
        return 1;
    };
    println!(
        "[m2] track: {}x{} {} {} bitrate={} size={} encrypt={} kid={} spade_a_len={} url={}",
        track.width,
        track.height,
        track.definition,
        track.codec_type,
        track.bitrate,
        track.size,
        track.encrypt,
        if track.kid.is_empty() { "none" } else { "yes" },
        track.spade_a.len(),
        url_summary(&track.main_url)
    );
    if track.encrypt && track.spade_a.is_empty() {
        println!("[m2] track: 加密轨道缺少 spade_a");
        return 1;
    }
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/media-probe");
    if let Err(e) = std::fs::create_dir_all(&dir) {
        println!("[m2] mkdir: FAIL {e}");
        return 1;
    }
    let enc_path = dir.join(format!("{}_enc.mp4", ep.vid));
    let dec_path = dir.join(format!("{}_dec.mp4", ep.vid));
    let t = Instant::now();
    let dl = match hg_media::download_to_file(&track.main_url, &enc_path) {
        Ok(n) => n,
        Err(e) => {
            println!("[m2] download: FAIL {e}");
            return 1;
        }
    };
    println!("[m2] download: OK ({} ms) bytes={dl} -> {}", t.elapsed().as_millis(), enc_path.display());
    let head = std::fs::read(&enc_path).map(|b| b[..b.len().min(16)].to_vec()).unwrap_or_default();
    println!(
        "[m2] enc head: hex={} is_mp4={}",
        head.iter().map(|b| format!("{b:02x}")).collect::<String>(),
        hg_media::looks_like_mp4(&head)
    );
    let t = Instant::now();
    let stats = if track.encrypt {
        match hg_media::decrypt_file(&enc_path, &dec_path, &track.spade_a) {
            Ok(s) => s,
            Err(e) => {
                println!("[m2] decrypt: FAIL {e}");
                return 1;
            }
        }
    } else {
        match hg_media::copy_plain(&enc_path, &dec_path) {
            Ok(s) => s,
            Err(e) => {
                println!("[m2] copy: FAIL {e}");
                return 1;
            }
        }
    };
    println!(
        "[m2] decrypt: OK ({} ms) encrypted={} codec={} video_samples={} audio_samples={} flag={} size={} -> {}",
        t.elapsed().as_millis(),
        stats.encrypted,
        stats.video_codec,
        stats.video_samples,
        stats.audio_samples,
        stats.key_flag,
        stats.file_size,
        dec_path.display()
    );
    let ff = match hg_media::Ffmpeg::load() {
        Ok(ff) => ff,
        Err(e) => {
            println!("[m2] ffmpeg load: FAIL {e}");
            return 1;
        }
    };
    println!("[m2] ffmpeg: {} (from {})", ff.version, ff.source_dir);
    let t = Instant::now();
    let mut media = match hg_media::ffmpeg::MediaFile::open(ff.clone(), &dec_path) {
        Ok(m) => m,
        Err(e) => {
            println!("[m2] open media: FAIL {e}");
            return 1;
        }
    };
    let sum = media.summary();
    println!(
        "[m2] media: OK ({} ms) {}x{} fps={:.2} duration={:.2}s video={} audio={} has_audio={}",
        t.elapsed().as_millis(),
        sum.width,
        sum.height,
        sum.fps,
        sum.duration,
        sum.video_codec,
        sum.audio_codec,
        sum.has_audio
    );
    let t = Instant::now();
    let mut frames = 0u32;
    let mut first = String::new();
    let mut last_pts = 0.0;
    loop {
        match media.next_video_frame() {
            Ok(Some(f)) => {
                if frames == 0 {
                    let nonzero = f.rgba.iter().filter(|b| **b != 0).count();
                    let r = f.rgba.iter().step_by(4).map(|v| *v as u64).sum::<u64>() / (f.rgba.len() / 4).max(1) as u64;
                    first = format!("{}x{} pts={:.3}s nonzero={} avgR={}", f.width, f.height, f.pts, nonzero, r);
                }
                last_pts = f.pts;
                frames += 1;
                if frames >= 30 {
                    break;
                }
            }
            Ok(None) => break,
            Err(e) => {
                println!("[m2] decode video: FAIL after {frames} frames: {e}");
                return 1;
            }
        }
    }
    println!(
        "[m2] decode video: OK ({} ms) frames={frames} first=[{first}] last_pts={last_pts:.3}s",
        t.elapsed().as_millis()
    );
    let t = Instant::now();
    match media.seek(5.0) {
        Ok(()) => match media.next_video_frame() {
            Ok(Some(f)) => println!("[m2] seek 5s: OK ({} ms) frame {}x{} pts={:.3}s", t.elapsed().as_millis(), f.width, f.height, f.pts),
            Ok(None) => println!("[m2] seek 5s: EOF"),
            Err(e) => println!("[m2] seek 5s: decode FAIL {e}"),
        },
        Err(e) => println!("[m2] seek 5s: FAIL {e}"),
    }
    let t = Instant::now();
    match media.decode_all_audio(&dec_path) {
        Ok(track) => {
            let secs = track.samples.len() as f64 / (track.sample_rate as f64 * track.channels as f64);
            let peak = track.samples.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
            let nonzero = track.samples.iter().filter(|s| **s != 0).count();
            println!(
                "[m2] decode audio: OK ({} ms) rate={} ch={} samples={} duration={:.2}s peak={} nonzero={nonzero}",
                t.elapsed().as_millis(),
                track.sample_rate,
                track.channels,
                track.samples.len(),
                secs,
                peak
            );
        }
        Err(e) => println!("[m2] decode audio: FAIL {e}"),
    }
    println!("[m2] media probe finished: total={} ms", total.elapsed().as_millis());
    0
}

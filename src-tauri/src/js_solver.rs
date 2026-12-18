//! Embedded QuickJS solver for YouTube's obfuscated `n` and `sig` parameters using `yt-dlp/ejs`
//! (Unlicense).
//!
//! Each YouTube player script (`base.js`) is preprocessed and compiled to stripped QuickJS bytecode
//! once per player version on disk. A dedicated worker thread handles solves with a 60s watchdog
//! and exits automatically after 20s of inactivity so JS runtime memory returns to the OS.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crossbeam_channel::{RecvTimeoutError, Sender};
use rquickjs::{qjs, Context, Runtime};
use tokio::sync::oneshot;

use crate::ytm_api::http_client;

const LIB_JS: &str = include_str!("../assets/ejs/yt.solver.lib.min.js");
const CORE_JS: &str = include_str!("../assets/ejs/yt.solver.core.min.js");

const WORKER_IDLE_TIMEOUT: Duration = Duration::from_secs(20);
const WORKER_STACK_BYTES: usize = 16 * 1024 * 1024;
const QJS_MAX_STACK_BYTES: usize = 8 * 1024 * 1024;
const PLAYER_TTL: Duration = Duration::from_secs(3600);
const JS_WATCHDOG: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct PlayerVersion {
    pub id: String,
    pub sts: u32,
}

type Reply<T> = oneshot::Sender<anyhow::Result<T>>;

enum SolverJob {
    Preprocess {
        base: String,
        reply: Reply<String>,
    },
    Solve {
        script_path: PathBuf,
        n: Option<String>,
        sig: Option<String>,
        reply: Reply<(Option<String>, Option<String>)>,
    },
}

pub struct JsSolver {
    dir: PathBuf,
    worker: Mutex<Option<Sender<SolverJob>>>,
    player: tokio::sync::Mutex<Option<(PlayerVersion, Instant)>>,
    last_failure: Mutex<Option<Instant>>,
}

impl JsSolver {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            dir: data_dir.join("ejs"),
            worker: Mutex::new(None),
            player: tokio::sync::Mutex::new(None),
            last_failure: Mutex::new(None),
        }
    }

    pub async fn player(&self) -> anyhow::Result<PlayerVersion> {
        let mut cached = self.player.lock().await;
        if let Some((ver, at)) = cached.as_ref()
            && at.elapsed() < PLAYER_TTL
        {
            return Ok(ver.clone());
        }
        if self
            .last_failure
            .lock()
            .unwrap()
            .is_some_and(|at| at.elapsed() < Duration::from_secs(300))
        {
            anyhow::bail!("YouTube player solver failed recently; backing off briefly");
        }
        match self.prepare().await {
            Ok(ver) => {
                *cached = Some((ver.clone(), Instant::now()));
                Ok(ver)
            }
            Err(err) => {
                *self.last_failure.lock().unwrap() = Some(Instant::now());
                Err(err)
            }
        }
    }

    async fn prepare(&self) -> anyhow::Result<PlayerVersion> {
        let iframe = http_client()
            .get("https://www.youtube.com/iframe_api")
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?;
        let id = extract_player_id(&iframe).ok_or_else(|| anyhow::anyhow!("missing player ID in iframe_api"))?;
        let script_path = self.dir.join(format!("{id}.js"));
        let sts_path = self.dir.join(format!("{id}.sts"));

        if let Some(sts) = fs::read_to_string(&sts_path).ok().and_then(|s| s.trim().parse().ok())
            && script_path.exists()
        {
            return Ok(PlayerVersion { id, sts });
        }

        let base_url = format!("https://www.youtube.com/s/player/{id}/player_ias.vflset/en_US/base.js");
        let base = http_client()
            .get(base_url)
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?;
        let sts = extract_sts(&base).ok_or_else(|| anyhow::anyhow!("no signatureTimestamp in player {id}"))?;

        let (reply, rx) = oneshot::channel();
        self.dispatch(SolverJob::Preprocess { base, reply })?;
        let preprocessed = rx.await??;

        if let Ok(entries) = fs::read_dir(&self.dir) {
            for entry in entries.flatten() {
                let _ = fs::remove_file(entry.path());
            }
        }
        fs::create_dir_all(&self.dir)?;
        fs::write(&script_path, preprocessed)?;
        fs::write(&sts_path, sts.to_string())?;
        Ok(PlayerVersion { id, sts })
    }

    pub async fn solve(
        &self,
        player: &PlayerVersion,
        n: Option<String>,
        sig: Option<String>,
    ) -> anyhow::Result<(Option<String>, Option<String>)> {
        let script_path = self.dir.join(format!("{}.js", player.id));
        let (reply, rx) = oneshot::channel();
        self.dispatch(SolverJob::Solve {
            script_path: script_path.clone(),
            n: n.clone(),
            sig: sig.clone(),
            reply,
        })?;
        match rx.await {
            Ok(res) => res,
            Err(_) => {
                let (reply, rx) = oneshot::channel();
                self.dispatch(SolverJob::Solve {
                    script_path,
                    n,
                    sig,
                    reply,
                })?;
                rx.await?
            }
        }
    }

    fn dispatch(&self, mut job: SolverJob) -> anyhow::Result<()> {
        let mut guard = self.worker.lock().unwrap();
        if let Some(tx) = guard.as_ref() {
            match tx.send(job) {
                Ok(()) => return Ok(()),
                Err(err) => job = err.0,
            }
        }
        let (tx, rx) = crossbeam_channel::unbounded::<SolverJob>();
        std::thread::Builder::new()
            .name("dyno-jsc".into())
            .stack_size(WORKER_STACK_BYTES)
            .spawn(move || {
            let mut loaded: Option<(PathBuf, Runtime, Context)> = None;
            loop {
                match rx.recv_timeout(WORKER_IDLE_TIMEOUT) {
                    Ok(SolverJob::Preprocess { base, reply }) => {
                        let _ = reply.send(preprocess_player(&base));
                    }
                    Ok(SolverJob::Solve {
                        script_path,
                        n,
                        sig,
                        reply,
                    }) => {
                        if loaded.as_ref().is_none_or(|(p, ..)| *p != script_path) {
                            loaded = None;
                            match load_solver(&script_path) {
                                Ok((rt, ctx)) => loaded = Some((script_path, rt, ctx)),
                                Err(err) => {
                                    let _ = reply.send(Err(err));
                                    continue;
                                }
                            }
                        }
                        let (_, rt, ctx) = loaded.as_ref().unwrap();
                        attach_watchdog(rt);
                        let _ = reply.send(run_solve(ctx, n, sig));
                    }
                    Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => return,
                }
            }
        })?;
        tx.send(job).map_err(|_| anyhow::anyhow!("failed to start JS solver worker"))?;
        *guard = Some(tx);
        Ok(())
    }
}

fn attach_watchdog(rt: &Runtime) {
    let deadline = Instant::now() + JS_WATCHDOG;
    rt.set_interrupt_handler(Some(Box::new(move || Instant::now() >= deadline)));
}

fn format_js_error(ctx: &rquickjs::Ctx, err: rquickjs::Error) -> anyhow::Error {
    if matches!(err, rquickjs::Error::Exception) {
        let ex = ctx.catch();
        let msg = ex
            .as_exception()
            .map(|e| e.to_string())
            .or_else(|| ex.as_string().and_then(|s| s.to_string().ok()));
        anyhow::anyhow!("js: {}", msg.unwrap_or_else(|| "exception".into()))
    } else {
        anyhow::anyhow!("js: {err}")
    }
}

fn preprocess_player(base: &str) -> anyhow::Result<String> {
    let rt = Runtime::new()?;
    rt.set_max_stack_size(QJS_MAX_STACK_BYTES);
    attach_watchdog(&rt);
    let ctx = Context::full(&rt)?;
    ctx.with(|ctx| {
        let input = serde_json::json!({
            "type": "player",
            "player": base,
            "output_preprocessed": true,
            "requests": []
        });
        let src = format!("{LIB_JS}\nObject.assign(globalThis, lib);\n{CORE_JS}\nJSON.stringify(jsc({input}))");
        let out: String = ctx.eval(src).map_err(|e| format_js_error(&ctx, e))?;
        let val: serde_json::Value = serde_json::from_str(&out)?;
        val["preprocessed_player"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| anyhow::anyhow!("ejs solver returned no preprocessed_player"))
    })
}

fn load_solver(script_path: &Path) -> anyhow::Result<(Runtime, Context)> {
    let rt = Runtime::new()?;
    rt.set_max_stack_size(QJS_MAX_STACK_BYTES);
    attach_watchdog(&rt);
    let ctx = Context::full(&rt)?;

    let bytecode_path = script_path.with_extension("qbc");
    let loaded_cached = fs::read(&bytecode_path)
        .ok()
        .is_some_and(|bc| eval_bytecode(&ctx, &bc).is_ok());

    if !loaded_cached {
        let pre = fs::read_to_string(script_path)?;
        let bc = compile_bytecode(&pre)?;
        eval_bytecode(&ctx, &bc)?;
        let _ = fs::write(&bytecode_path, bc);
    }
    Ok((rt, ctx))
}

fn compile_bytecode(pre: &str) -> anyhow::Result<Vec<u8>> {
    let rt = Runtime::new()?;
    rt.set_max_stack_size(QJS_MAX_STACK_BYTES);
    attach_watchdog(&rt);
    let ctx = Context::full(&rt)?;
    let src = format!("var _r = {{n: null, sig: null}};\n(function (_result) {{\n{pre}\n}})(_r);\n\0");
    ctx.with(|ctx| unsafe {
        let raw = ctx.as_raw().as_ptr();
        let compile_flags = (qjs::JS_EVAL_TYPE_GLOBAL | qjs::JS_EVAL_FLAG_COMPILE_ONLY) as i32;
        let func = qjs::JS_Eval(raw, src.as_ptr().cast(), (src.len() - 1) as _, c"solver.js".as_ptr(), compile_flags);
        if qjs::JS_IsException(func) {
            return Err(format_js_error(&ctx, rquickjs::Error::Exception));
        }
        let mut len = 0;
        let write_flags = (qjs::JS_WRITE_OBJ_BYTECODE | qjs::JS_WRITE_OBJ_STRIP_SOURCE | qjs::JS_WRITE_OBJ_STRIP_DEBUG) as i32;
        let buf = qjs::JS_WriteObject(raw, &mut len, func, write_flags);
        qjs::JS_FreeValue(raw, func);
        anyhow::ensure!(!buf.is_null(), "failed to serialize QuickJS solver bytecode");
        let bytes = std::slice::from_raw_parts(buf, len as usize).to_vec();
        qjs::js_free(raw, buf.cast());
        Ok(bytes)
    })
}

fn eval_bytecode(ctx: &Context, bytecode: &[u8]) -> anyhow::Result<()> {
    ctx.with(|ctx| unsafe {
        let raw = ctx.as_raw().as_ptr();
        let obj = qjs::JS_ReadObject(raw, bytecode.as_ptr(), bytecode.len() as _, qjs::JS_READ_OBJ_BYTECODE as i32);
        if qjs::JS_IsException(obj) {
            return Err(format_js_error(&ctx, rquickjs::Error::Exception));
        }
        let val = qjs::JS_EvalFunction(raw, obj);
        if qjs::JS_IsException(val) {
            return Err(format_js_error(&ctx, rquickjs::Error::Exception));
        }
        qjs::JS_FreeValue(raw, val);
        Ok(())
    })
}

fn run_solve(
    ctx: &Context,
    n: Option<String>,
    sig: Option<String>,
) -> anyhow::Result<(Option<String>, Option<String>)> {
    ctx.with(|ctx| {
        let n_out = match n {
            Some(val) => {
                let arg = serde_json::to_string(&val)?;
                let out: String = ctx
                    .eval(format!("_r.n ? _r.n({arg}) : ''"))
                    .map_err(|e| format_js_error(&ctx, e))?;
                anyhow::ensure!(!out.is_empty(), "n-solver returned empty output");
                Some(out)
            }
            None => None,
        };
        let sig_out = match sig {
            Some(val) => {
                let arg = serde_json::to_string(&val)?;
                let out: String = ctx
                    .eval(format!("_r.sig ? _r.sig({arg}) : ''"))
                    .map_err(|e| format_js_error(&ctx, e))?;
                anyhow::ensure!(!out.is_empty(), "sig-solver returned empty output");
                Some(out)
            }
            None => None,
        };
        Ok((n_out, sig_out))
    })
}

fn extract_player_id(iframe_api: &str) -> Option<String> {
    // YouTube's iframe_api may escape forward slashes as `\/s\/player\/<id>\/`.
    let normalized = iframe_api.replace("\\/", "/");
    let marker = "/s/player/";
    let idx = normalized.find(marker)? + marker.len();
    let rest = &normalized[idx..];
    let end = rest.find('/')?;
    let id = &rest[..end];
    (!id.is_empty()).then(|| id.to_string())
}

fn extract_sts(base_js: &str) -> Option<u32> {
    for needle in ["signatureTimestamp:", "signatureTimestamp="] {
        if let Some(pos) = base_js.find(needle) {
            let digits: String = base_js[pos + needle.len()..]
                .chars()
                .skip_while(|c| c.is_ascii_whitespace())
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if let Ok(sts) = digits.parse() {
                return Some(sts);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_player_id_and_sts() {
        let iframe = r#"var scriptUrl = 'https://www.youtube.com/s/player/a1b2c3d4/player_ias.vflset/en_US/base.js';"#;
        assert_eq!(extract_player_id(iframe).as_deref(), Some("a1b2c3d4"));

        let escaped = r#"var scriptUrl = 'https:\/\/www.youtube.com\/s\/player\/adc1f0ef\/www-widgetapi.vflset\/www-widgetapi.js';"#;
        assert_eq!(extract_player_id(escaped).as_deref(), Some("adc1f0ef"));

        let js = r#"var x={signatureTimestamp:20145,other:1};"#;
        assert_eq!(extract_sts(js), Some(20145));
    }

    #[test]
    fn quickjs_solves_embedded_synthetic_fn() {
        let rt = Runtime::new().unwrap();
        let ctx = Context::full(&rt).unwrap();
        ctx.with(|ctx| {
            ctx.eval::<(), _>("var _r = { n: (x) => x + '_ok', sig: (s) => s.split('').reverse().join('') };")
                .unwrap();
        });
        let (n, sig) = run_solve(&ctx, Some("n12".into()), Some("abc".into())).unwrap();
        assert_eq!(n.as_deref(), Some("n12_ok"));
        assert_eq!(sig.as_deref(), Some("cba"));
    }
}

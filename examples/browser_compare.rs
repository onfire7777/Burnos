//! Reproducible browser CLI comparison using self-contained data URLs.
//! No network, personal profile, real site data or model-generated scripts.
//! rustc --edition 2024 -O examples/browser_compare.rs -o /tmp/compare
//! /tmp/compare OBSCURA_NO_RENDER MOLI OBSCURA_STANDARD
use std::{
    env, io,
    path::Path,
    process::{Command, Stdio},
    time::Instant,
};
struct Case(&'static str, &'static str, &'static str);
const CASES: &[Case] = &[
    Case(
        "page",
        "<title>Orbit</title><main>Ready</main>",
        "document.title==='Orbit' && document.querySelector('main').textContent==='Ready'",
    ),
    Case(
        "button",
        "<output>0</output><button onclick=\"document.querySelector('output').textContent='1'\">Add</button>",
        "(() => {document.querySelector('button').click();return document.querySelector('output').textContent==='1'})()",
    ),
    Case(
        "checkbox",
        "<label for=box>Allow</label><input type=checkbox id=box>",
        "(() => {document.querySelector('label').click();return document.querySelector('input').checked})()",
    ),
    Case(
        "disabled",
        "<button disabled onclick='document.title=1'>Next</button>",
        "(() => {document.querySelector('button').click();return document.title!=='1'})()",
    ),
    Case(
        "field",
        "<label for=q>Query</label><input id=q oninput='document.title=this.value'>",
        "(() => {const x=document.querySelector('#q'); x.focus();x.value='orbit';x.dispatchEvent(new Event('input',{bubbles:true}));return document.activeElement===x && document.title==='orbit'})()",
    ),
    Case(
        "form",
        "<form><input name=q value=orbit><select name=day><option>Mon</option><option selected>Tue</option></select></form>",
        "(() => {const data=new FormData(document.querySelector('form'));return data.get('q')==='orbit' && data.get('day')==='Tue'})()",
    ),
    Case(
        "async",
        "<main>Old</main><script>Promise.resolve().then(()=>document.querySelector('main').textContent='Updated')</script>",
        "document.querySelector('main').textContent==='Updated'",
    ),
    Case(
        "shadow",
        "<section></section><script>document.querySelector('section').attachShadow({mode:'open'}).innerHTML='<button>Ready</button>'</script>",
        "document.querySelector('section').shadowRoot.querySelector('button').textContent==='Ready'",
    ),
    Case(
        "css",
        "<style>.quiet {display:none}</style><button class=quiet>Secret</button><button>Public</button>",
        "(() => {const a=document.querySelectorAll('button');return getComputedStyle(a[0]).display==='none' && getComputedStyle(a[1]).display!=='none'})()",
    ),
    Case(
        "geometry",
        "<style>button{position:absolute;left:7px;top:24px;width:140px;height:42px}</style><button>Click</button>",
        "(() => {const r=document.querySelector('button').getBoundingClientRect();return r.left===7 && r.top===24 && r.width===140 && r.height===42})()",
    ),
];
fn data(html: &str) -> String {
    let mut url = "data:text/html;charset=utf-8,".to_owned();
    for b in format!("<!doctype html><body>{html}</body>").bytes() {
        if b.is_ascii_alphanumeric() {
            url.push(char::from(b))
        } else {
            url.push_str(&format!("%{b:02X}"))
        }
    }
    url
}
fn measure(exe: &Path, moli: bool, layout: bool, case: &Case) -> io::Result<(bool, u128)> {
    let mut cmd = Command::new(exe);
    cmd.stdin(Stdio::null()).arg("fetch");
    if moli {
        cmd.args([
            "--block-private-networks",
            "--timeout-ms",
            "5000",
            "--wait",
            "load",
        ]);
        if layout {
            cmd.arg("--lazy");
        }
    } else {
        cmd.args(["--timeout", "5", "--wait-until", "load"]);
    }
    cmd.arg("--eval")
        .arg(format!("({}) ? 'MATCH' : 'MISMATCH'", case.2))
        .arg(data(case.1));
    let start = Instant::now();
    let output = cmd.output()?;
    let us = start.elapsed().as_micros();
    let ok = output.status.success() && output.stdout.trim_ascii() == b"MATCH";
    if !ok && env::var_os("BURNOS_COMPARE_LOG").is_some() {
        eprintln!(
            "{} {} {:?} {}",
            case.0,
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
                .lines()
                .last()
                .unwrap_or("")
        );
    }
    Ok((ok, us))
}
fn main() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    assert_eq!(
        args.len(),
        3,
        "supply Obscura no-render, Moli and Obscura standard"
    );
    let engines = [
        ("obscura-lite", 0, false),
        ("obscura", 2, false),
        ("moli", 1, false),
        ("moli-layout", 1, true),
    ];
    println!("engine,case,run,pass,us");
    for pass in 0..8 {
        for (i, c) in CASES.iter().enumerate() {
            for j in 0..engines.len() {
                let (name, index, layout) = engines[(pass + i + j) % engines.len()];
                let (ok, us) = measure(Path::new(&args[index]), index == 1, layout, c)?;
                println!("{name},{},{pass},{},{us}", c.0, usize::from(ok));
            }
        }
    }
    Ok(())
}

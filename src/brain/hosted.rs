//! Provider inference never receives local memory, skill documents, terminal
//! output, desktop observations or file contents. A local tool result stays
//! local. Changes come back through the same typed review as the GGUF path.
use super::*;
use crate::cloud::Route;

pub(crate) fn remote(req: Request, route: Route) {
    let fail = req.events.clone();
    let (id, run) = (req.job.id, req.job.run);
    if std::thread::Builder::new()
        .name("burnos-hosted-inference".into())
        .spawn(move || {
            let mut trace = vec![format!("Provider {}", route.label())];
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_request(&req, route, &mut trace)
            }))
            .unwrap_or_else(|_| Err("The provider request stopped unexpectedly.".into()));
            if req.check().is_err() {
                return;
            }
            match result {
                Ok(Outcome::Review(tool)) => {
                    let _ = req.events.send(Event::Propose {
                        id,
                        run,
                        tool,
                        trace,
                    });
                }
                Ok(Outcome::Reply(answer)) => req.finish(Ok(answer), trace),
                Err(e) => req.finish(Err(e), trace),
            }
        })
        .is_err()
    {
        let _ = fail.send(Event::Done {
            id,
            run,
            success: false,
            answer: "Couldn't start a provider request.".into(),
            trace: vec![],
        });
    }
}

fn run_request(req: &Request, route: Route, trace: &mut Vec<String>) -> Result<Outcome> {
    req.check()?;
    let agent = req.job.role == Role::Agent;
    let tools = needs_tools(&req.job.role, &req.job.goal);
    if req.job.role == Role::Terminal
        || req.recollection.is_some()
        || !req.context.is_empty()
        || req.job.skill.is_some()
        || req.job.memory_source.is_some()
        || req.job.grant != Some(route.grant)
        || req.history.iter().any(|turn| turn.hosted != req.job.grant)
        || req.job.provider.as_deref() != Some(route.label().as_str())
    {
        return Err("This task needs to run locally.".into());
    }
    req.step("Waiting for the cloud model");
    let mut early = req.early_speech && !agent;
    let answer = route.answer(
        if tools { AGENT } else { TALK },
        &req.history,
        &req.job.goal,
        agent,
        &req.cancel,
        |text| {
            if early && opening::offer(req, text) {
                early = false
            }
        },
    )?;
    req.check()?;
    if !tools || !(answer.starts_with('{') || answer.starts_with("```")) {
        return Ok(Outcome::Reply(answer));
    }
    let tool = Tool::parse(&answer)?;
    if tool.read_only() {
        req.step("Reading locally");
        let result = tool.run(&req.root, &req.job.cwd, &req.cancel)?;
        trace.push(format!("Local result only. {tool:?}"));
        return Ok(Outcome::Reply(result));
    }
    Ok(Outcome::Review(tool))
}

//! Confirm one complete expression. Only fresh observations advance it.
//! The first inspection is read-only. A voice interruption drops the plan.
use super::{Action, Card, Harness, Reply, answers::Expression};
use crate::{
    Result, commands,
    desktop::calculator::{self, Progress, Step},
    platform::applications::Running,
};
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

#[derive(Clone, Debug)]
pub(super) struct Calculation {
    front: Running,
    check: Step,
    answer: i64,
    next: Instant,
    expiry: Instant,
    hard_expiry: Instant,
    last_poll: Instant,
}

fn request(line: &str) -> Option<&str> {
    let plain = commands::polite(line);
    let plain = plain.strip_suffix(" for me").unwrap_or(plain);
    if let Some(body) = plain
        .strip_prefix("use calculator to ")
        .or_else(|| plain.strip_prefix("use the calculator to "))
    {
        return ["enter ", "calculate ", "compute ", "work out ", "type ", "do "]
            .into_iter()
            .find_map(|verb| body.strip_prefix(verb));
    }
    ["enter ", "calculate ", "compute ", "work out ", "type "]
        .into_iter()
        .find_map(|p| plain.strip_prefix(p))
        .and_then(|s| {
            s.strip_suffix(" in calculator")
                .or_else(|| s.strip_suffix(" into calculator"))
                .or_else(|| s.strip_suffix(" on calculator"))
                .or_else(|| s.strip_suffix(" in the calculator"))
                .or_else(|| s.strip_suffix(" into the calculator"))
                .or_else(|| s.strip_suffix(" on the calculator"))
        })
}

fn system_calculator(front: &Running) -> bool {
    if front.pid <= 1 || front.born == 0 {
        return false;
    }
    if front.image == "/System/Applications/Calculator.app" {
        return true;
    }
    let name = front.image.to_ascii_lowercase();
    let Some((drive, path)) = name.split_once(':') else {
        return false;
    };
    if drive.len() != 1 || !drive.as_bytes()[0].is_ascii_alphabetic() {
        return false;
    }
    let Some(path) = path.strip_prefix(r"\program files\windowsapps\microsoft.windowscalculator_")
    else {
        return false;
    };
    let Some((package, program)) = path.split_once('\\') else {
        return false;
    };
    package.ends_with("__8wekyb3d8bbwe")
        && matches!(program, "calculatorapp.exe" | "calculator.exe")
}

impl Harness {
    pub(super) fn calculator_request(&mut self, line: &str) -> Result<Option<Reply>> {
        let Some(text) = request(line) else {
            return Ok(None);
        };
        let expr = Expression::parse(text)
            .ok_or("Say one operation, like “Use Calculator to enter 23 plus 19.”")?;
        let answer = expr
            .answer()
            .filter(|n| n.unsigned_abs() <= 999_999)
            .ok_or(
                "I can verify whole-number results up to six digits in Calculator. No input sent.",
            )?;
        let Expression { left, op, right } = expr;
        let operation = match op {
            '+' => "plus",
            '-' => "minus",
            '*' => "times",
            '/' => "divided by",
            _ => return Err("Unsupported calculation.".into()),
        };
        let description = format!("{left} {operation} {right}");
        if self.desktop.preview_only {
            return Ok(Some(Reply::new(
                Card::Desktop,
                format!("Preview only. Enter {description} in Calculator."),
            )));
        }
        let front = self.input_application()?;
        if !system_calculator(&front) {
            return Err("Bring the system Calculator to the front. No input sent.".into());
        }
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let check = Step {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            pid: front.pid,
            bind: true,
            keys: format!("{left}{op}{right}="),
            key: None,
            entered: String::new(),
            result: None,
        };
        // A leading zero would give no observable response to the first tap.
        if left == 0 {
            return Err("Start with a positive whole number. No input sent.".into());
        }
        if self.desktop.calculator(&check)? != Progress::Verified
            || self.input_application()? != front
        {
            return Err(calculator::RESET.into());
        }
        let now = Instant::now();
        let calc = Calculation {
            front,
            check,
            answer,
            next: now,
            expiry: now,
            hard_expiry: now,
            last_poll: now,
        };
        Ok(Some(self.review(
            Action::Calculate(Box::new(calc)),
            format!("Enter {description} and press equals in Calculator? The display is zero."),
        )))
    }
    pub(super) fn stop_calculation(&mut self) -> Option<Reply> {
        let c = self.calculation.take()?;
        self.epoch += 1;
        self.bump_speech();
        let message = if c.check.entered.is_empty() {
            "Cancelled. No Calculator input sent."
        } else {
            "Stopped. Check Calculator for partial input."
        };
        Some(Reply::silent(Card::Caption, message))
    }
    pub(super) fn start_calculation(&mut self, mut calc: Calculation) -> Result<Reply> {
        if self.input_application()? != calc.front {
            return Err(calculator::CHANGED.into());
        }
        calc.check.bind = false;
        let now = Instant::now();
        // Let pending voice events arrive before dispatching anything.
        calc.next = now + Duration::from_millis(90);
        calc.expiry = now + Duration::from_secs(5);
        calc.hard_expiry = now + Duration::from_secs(15);
        calc.last_poll = now;
        self.calculation = Some(calc);
        Ok(Reply::silent(Card::Desktop, "Checking Calculator…"))
    }
    pub(super) fn poll_calculation(
        &mut self,
        now: Instant,
        occupied: bool,
    ) -> Result<Option<Reply>> {
        let Some(mut c) = self.calculation.take() else {
            return Ok(None);
        };
        if self.muted || self.input_off || self.dictating || !self.awake || self.has_pending() {
            return Err(calculator::CHANGED.into());
        }
        if now >= c.expiry || now >= c.hard_expiry {
            return Err(calculator::UNVERIFIED.into());
        }
        let elapsed = now.saturating_duration_since(c.last_poll);
        c.last_poll = now;
        if occupied {
            // Pause the active timeout for actual elapsed wall time while voice
            // I/O is busy, strictly bounded by `hard_expiry`.
            c.expiry = (c.expiry + elapsed).min(c.hard_expiry);
            self.calculation = Some(c);
            return Ok(None);
        }
        if now < c.next {
            self.calculation = Some(c);
            return Ok(None);
        }
        if self.input_application().ok().as_ref() != Some(&c.front) {
            return Err(calculator::CHANGED.into());
        }
        c.check.key = c
            .check
            .keys
            .as_bytes()
            .get(c.check.entered.len())
            .copied()
            .map(char::from);
        if c.check.key.is_none() {
            c.check.result = Some(c.answer)
        }
        let progress = self.desktop.calculator(&c.check)?;
        match (progress, c.check.key) {
            (Progress::Verified, None) => {
                if self.input_application().ok().as_ref() != Some(&c.front) {
                    return Err(calculator::UNVERIFIED.into());
                }
                return Ok(Some(Reply::new(
                    Card::Desktop,
                    format!("Calculator shows {}.", c.answer),
                )));
            }
            (Progress::Sent, Some(key)) => c.check.entered.push(key),
            (Progress::Waiting, _) => (),
            _ => return Err(calculator::UNVERIFIED.into()),
        }
        c.next = now + Duration::from_millis(45);
        self.calculation = Some(c);
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_system_app_and_a_complete_request_are_eligible() {
        let mut front = Running {
            pid: 100,
            born: 20,
            label: "Calculator".into(),
            image: "/System/Applications/Calculator.app".into(),
            #[cfg(windows)]
            window: 1000,
        };
        assert!(system_calculator(&front));
        front.image = r"C:\Program Files\WindowsApps\Microsoft.WindowsCalculator_11.0.0.0_x64__8wekyb3d8bbwe\CalculatorApp.exe".into();
        assert!(system_calculator(&front));
        front.born = 0;
        assert!(!system_calculator(&front));
        front.born = 20;
        for path in [
            "/Applications/Calculator.app",
            r"C:\Temp\CalculatorApp.exe",
            r"C:\Windows\System32\ApplicationFrameHost.exe",
            r"C:\Program Files\WindowsApps\Microsoft.WindowsCalculator_1__unrelated\CalculatorApp.exe",
            r"C:\Program Files\WindowsApps\Microsoft.WindowsCalculator_1__8wekyb3d8bbwe\helper\CalculatorApp.exe",
        ] {
            front.image = path.into();
            assert!(!system_calculator(&front));
        }
        for ask in [
            "use the calculator to enter 23 plus 19",
            "could you enter 23 plus 19 into the calculator please",
            "calculate 23 plus 19 in calculator",
            "please use calculator to type 23 plus 19 for me",
        ] {
            assert_eq!(request(ask), Some("23 plus 19"));
        }
        for ask in [
            "what is 23 plus 19",
            "show me how to use calculator to enter 23 plus 19",
            "never enter 23 plus 19 into calculator",
            "type 23 plus 19 in notes",
            "use calculator to enter 23 plus 19 then save the result",
            "use calculator to add 23 minus 19",
        ] {
            assert!(request(ask).and_then(Expression::parse).is_none());
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod mac_tests;

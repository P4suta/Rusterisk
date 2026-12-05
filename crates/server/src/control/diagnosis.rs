use super::{endpoint_resource, Control, ControlError};
use rusterisk_api::{
    diagnosis::{ChannelDiagnosis, Disposition, RouteDiagnosis, RouteStep},
    ChannelId,
};
use rusterisk_config::{expand_variables, Application, ExpansionError};
use std::collections::BTreeSet;

#[derive(Debug)]
struct ExpansionLimit;

fn resolve(value: &str, extension: &str) -> Result<Option<String>, ExpansionLimit> {
    match expand_variables(value, |name| {
        (name == "EXTEN").then(|| extension.to_owned()).ok_or(())
    }) {
        Ok(value) => Ok((!value.contains("${")).then_some(value)),
        Err(ExpansionError::Capacity) => Err(ExpansionLimit),
        Err(ExpansionError::Syntax(_) | ExpansionError::Resolve(())) => Ok(None),
    }
}

impl Control {
    pub(crate) fn diagnose_channel(
        &self,
        id: &ChannelId,
    ) -> Result<ChannelDiagnosis, ControlError> {
        let entry = self
            .channels
            .get(id)
            .ok_or(ControlError::NotFound("Channel not found"))?;
        use rusterisk_api::diagnosis::HoldSource;
        let hold_source = match (
            entry.call.media() == rusterisk_core::MediaState::Held,
            !entry.call.peer_direction().can_receive(),
        ) {
            (true, true) => Some(HoldSource::Both),
            (true, false) => Some(HoldSource::Server),
            (false, true) => Some(HoldSource::Peer),
            (false, false) => None,
        };
        Ok(ChannelDiagnosis {
            id: id.clone(),
            generation: entry.call.generation(),
            creationtime: entry.snapshot.creationtime.clone(),
            state: entry.snapshot.state,
            held: hold_source.is_some(),
            hold_source,
            endpoint: entry.endpoint.clone(),
        })
    }

    pub(crate) fn diagnose_extension(
        &self,
        context: String,
        extension: String,
    ) -> Result<RouteDiagnosis, ControlError> {
        let channels = self
            .channels
            .iter()
            .filter(|(_, entry)| {
                entry.snapshot.dialplan.context == context
                    && entry.snapshot.dialplan.exten == extension
            })
            .map(|(id, _)| id.clone())
            .collect();
        let routes = &self.settings.get(self.settings.current())?.routes;
        let trace = RouteTrace::from_priority(routes, &context, &extension, 1);
        let destinations = trace
            .targets
            .iter()
            .map(|target| {
                let endpoint = target
                    .as_deref()
                    .and_then(|target| endpoint_resource(target).ok());
                self.endpoints.diagnose(endpoint)
            })
            .collect();
        Ok(RouteDiagnosis {
            context,
            extension,
            channels,
            steps: trace.steps,
            disposition: trace.disposition,
            application: trace.application,
            destinations,
        })
    }
}

struct RouteTrace {
    steps: Vec<RouteStep>,
    disposition: Disposition,
    application: Option<String>,
    targets: Vec<Option<String>>,
}

impl RouteTrace {
    fn from_priority(
        routes: &rusterisk_config::CompiledDialplan,
        context: &str,
        extension: &str,
        priority: u16,
    ) -> Self {
        let mut trace = Self {
            steps: Vec::new(),
            disposition: Disposition::Missing,
            application: None,
            targets: Vec::new(),
        };
        trace.disposition = trace
            .follow(routes, context, extension, priority)
            .unwrap_or(Disposition::Limit);
        trace
    }

    fn follow(
        &mut self,
        routes: &rusterisk_config::CompiledDialplan,
        context: &str,
        extension: &str,
        mut priority: u16,
    ) -> Result<Disposition, ExpansionLimit> {
        let mut site = context.to_owned();
        let mut number = extension.to_owned();
        let mut seen = BTreeSet::new();
        Ok(loop {
            let Some(index) = routes.position(&site, &number, priority) else {
                break if self.steps.is_empty() {
                    Disposition::Missing
                } else {
                    Disposition::End
                };
            };
            if !seen.insert((index, number.clone())) {
                break Disposition::Loop;
            }
            if seen.len() > 128 {
                break Disposition::Limit;
            }
            let step = &routes.program().steps[usize::from(index)];
            let operation = match step.application {
                Application::NoOp(_) => "NoOp",
                Application::Set { .. } => "Set",
                Application::Answer => "Answer",
                Application::Dial { .. } => "Dial",
                Application::Stasis { .. } => "Stasis",
                Application::Playback(_) => "Playback",
                Application::Wait(_) => "Wait",
                Application::Goto { .. } => "Goto",
                Application::Hangup => "Hangup",
            };
            self.steps.push(RouteStep {
                context: site.clone(),
                pattern: step.extension.clone(),
                priority,
                operation: operation.to_owned(),
            });
            match &step.application {
                Application::Stasis { application, .. } => {
                    self.application = resolve(application, &number)?;
                    break Disposition::Stasis;
                }
                Application::Dial { destinations, .. } => {
                    for destination in destinations {
                        self.targets.push(resolve(destination, &number)?);
                    }
                    break Disposition::Dial;
                }
                Application::Goto {
                    context,
                    extension,
                    priority: next,
                } => {
                    let Some(next_site) = resolve(context.as_deref().unwrap_or(&site), &number)?
                    else {
                        break Disposition::Dynamic;
                    };
                    let Some(next_number) =
                        resolve(extension.as_deref().unwrap_or(&number), &number)?
                    else {
                        break Disposition::Dynamic;
                    };
                    site = next_site;
                    number = next_number;
                    priority = *next;
                }
                Application::Hangup => break Disposition::Hangup,
                Application::NoOp(_)
                | Application::Set { .. }
                | Application::Answer
                | Application::Playback(_)
                | Application::Wait(_) => {
                    let Some(next) = priority.checked_add(1) else {
                        break Disposition::End;
                    };
                    priority = next;
                }
            }
        })
    }
}

pub fn explain_migration(
    report: rusterisk_config::MigrationReport,
    mut output: impl std::io::Write,
) -> std::io::Result<()> {
    for point in report.points {
        writeln!(
            output,
            "extensions.conf:{}  {}/{},{}  port unsupported {} application or arguments",
            point.line,
            point.context.escape_debug(),
            point.extension.escape_debug(),
            point.priority,
            point.application.escape_debug()
        )?;
    }
    if let Some(plan) = report.partial_dialplan {
        write_dialplan(plan, true, output)?;
    }
    Ok(())
}

pub fn explain_dialplan(
    plan: rusterisk_config::Dialplan,
    output: impl std::io::Write,
) -> std::io::Result<()> {
    write_dialplan(plan, false, output)
}

fn write_dialplan(
    plan: rusterisk_config::Dialplan,
    partial: bool,
    mut output: impl std::io::Write,
) -> std::io::Result<()> {
    let routes = plan.compile();
    for start in &routes.program().steps {
        if start.priority > 1 {
            let Some(previous) =
                routes.position(&start.context, &start.extension, start.priority - 1)
            else {
                continue;
            };
            let operation = match &routes.program().steps[usize::from(previous)].application {
                Application::Dial { .. } => "Dial",
                Application::Stasis { .. } => "Stasis",
                Application::Answer
                | Application::Goto { .. }
                | Application::Hangup
                | Application::NoOp(_)
                | Application::Playback(_)
                | Application::Set { .. }
                | Application::Wait(_) => continue,
            };
            write!(output, "if {operation} returns: ")?;
        }
        write!(
            output,
            "{}/{}  ",
            start.context.escape_debug(),
            start.extension.escape_debug()
        )?;
        if start.extension.starts_with('_') {
            writeln!(output, "pattern matched at call time")?;
            continue;
        }
        let trace =
            RouteTrace::from_priority(&routes, &start.context, &start.extension, start.priority);
        if partial
            && (matches!(trace.disposition, Disposition::Missing | Disposition::End)
                || trace.steps.iter().any(|step| step.pattern.starts_with('_')))
        {
            writeln!(output, "route unresolved in partial dialplan")?;
            continue;
        }
        for step in &trace.steps {
            write!(
                output,
                "{}/{},{} {}  ",
                step.context.escape_debug(),
                step.pattern.escape_debug(),
                step.priority,
                step.operation
            )?;
        }
        match trace.disposition {
            Disposition::Dial => {
                for target in &trace.targets {
                    match target {
                        Some(value) if endpoint_resource(value).is_ok() => {
                            write!(output, " {}", value.escape_debug())?
                        }
                        Some(_) => write!(output, " invalid PJSIP destination")?,
                        None => write!(output, " destination selected at call time")?,
                    }
                }
            }
            Disposition::Stasis => match trace.application {
                Some(app) => write!(output, "application {}", app.escape_debug())?,
                None => write!(output, "application selected at call time")?,
            },
            Disposition::Dynamic => write!(output, "destination selected at call time")?,
            Disposition::Missing => write!(output, "missing priority")?,
            Disposition::Loop => write!(output, "routing loop")?,
            Disposition::Limit => write!(output, "route trace limit reached")?,
            Disposition::End => write!(output, "end of route")?,
            Disposition::Hangup => {}
        }
        writeln!(output)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_route_values_respect_the_dialplan_expansion_boundary() -> Result<(), ExpansionLimit> {
        let limit = "7".repeat(4096);
        assert_eq!(
            resolve("${EXTEN}", &limit)?.as_deref(),
            Some(limit.as_str())
        );
        assert!(resolve("x${EXTEN}", &limit).is_err());
        assert!(resolve("${CALLERID(num)}", "201")?.is_none());
        assert_eq!(
            resolve("PJSIP/${EXTEN}", "201")?.as_deref(),
            Some("PJSIP/201")
        );
        Ok(())
    }
}

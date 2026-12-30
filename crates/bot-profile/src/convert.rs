//! Converts validated, assembled profile IR into `bot_core::profile::Snapshot`.
use crate::{
    hash::canonical_json,
    model::{self, Built, Match, Source, TriggerTarget},
};
use bot_core::{
    command::JsonPayload,
    id::{ProfileId, Revision, SecretName},
    profile::{
        Agent, Binding, ResponseMode, Skill, Snapshot, Tool, Trigger, TriggerSource,
        TriggerTarget as Target,
    },
};
use serde_json::Value;

pub fn to_core(built: Built, revision: Revision, policy_revision: Revision) -> Snapshot {
    let Built {
        parts,
        guard_yaml,
        agents,
    } = built;
    Snapshot {
        id: ProfileId(parts.id),
        revision,
        policy_revision,
        timezone: parts.timezone,
        model: parts.model,
        agents: agents.into_iter().map(|(id, a)| (id, agent(&a))).collect(),
        bindings: parts
            .bindings
            .into_iter()
            .map(|(id, b)| {
                (
                    id,
                    Binding {
                        agent: b.agent,
                        source: b.kind,
                    },
                )
            })
            .collect(),
        roles: parts.roles,
        member_names: parts
            .members
            .iter()
            .filter_map(|(id, m)| Some((id.clone(), m.name.clone()?)))
            .collect(),
        members: parts
            .members
            .into_iter()
            .map(|(id, m)| (id, m.roles))
            .collect(),
        super_admins: parts.super_admins,
        features: parts.features,
        levels: Default::default(),
        policy: parts.policy,
        secrets: parts
            .secrets
            .iter()
            .filter_map(|s| SecretName::parse(s))
            .collect(),
        guard_yaml,
    }
}

fn agent(a: &model::Agent) -> Agent {
    Agent {
        dir: a.dir.clone(),
        description: a.description.clone(),
        builtin: a.builtin.clone(),
        tool_exposure: a.tool_exposure,
        context: a.context,
        reply_split: a.reply_split,
        parallel_reads: a.parallel_reads,
        parent: a.parent.clone(),
        model: a.model.clone(),
        instructions: a.parts.join("\n\n"),
        env: a.env.clone(),
        scopes: a.ceiling.clone(),
        skills: a
            .skills
            .iter()
            .map(|s| {
                let tools = s.tools.iter().map(|t| (t.id.clone(), tool(t))).collect();
                (
                    s.name.clone(),
                    Skill {
                        description: s.description.clone(),
                        instructions: s.instructions.clone(),
                        tools,
                    },
                )
            })
            .collect(),
        knowledge: a.knowledge.clone(),
        memory_seeds: a.memory.clone(),
        triggers: a.triggers.iter().map(trigger).collect(),
        guard_yaml: a.guard_yaml.clone(),
    }
}

fn tool(t: &model::Tool) -> Tool {
    Tool {
        server: t.server.clone(),
        revision: t.revision.clone(),
        // Tools with arg-selected recipients escalate to Irreversible; declared class stays in the revision hash.
        class: t.risk(),
        scopes: t.scopes.clone(),
        input: t.input.clone(),
        description: t.description.clone(),
        env: t.env.clone(),
        secrets: t.secrets.clone(),
        egress: t.egress.clone(),
        effects: t.effects,
        external: t.external,
        destination: t.destination.clone(),
        definition: t.definition.clone(),
        mcp_name: t.mcp_name.clone(),
        timeout_secs: t.timeout_secs,
    }
}

fn trigger(t: &model::Trigger) -> Trigger {
    let on = match &t.on {
        Source::Cron {
            cron,
            beat,
            principal,
            approver,
        } => TriggerSource::Cron {
            schedule: cron.as_str().to_owned(),
            beat: *beat,
            principal: principal.clone(),
            approver: approver.clone(),
        },
        Source::Message { binding } => TriggerSource::Event {
            binding: binding.clone(),
            event: "message".to_owned(),
        },
        Source::ThreadReply { binding } => TriggerSource::Event {
            binding: binding.clone(),
            event: "thread-reply".to_owned(),
        },
        Source::Reaction { binding } => TriggerSource::Event {
            binding: binding.clone(),
            event: "reaction".to_owned(),
        },
        Source::Http {
            method,
            path,
            binding,
            sync,
        } => TriggerSource::Http {
            binding: binding.clone(),
            method: method.clone(),
            path: path.clone(),
            response: if *sync {
                ResponseMode::Sync
            } else {
                ResponseMode::Accepted
            },
        },
    };
    let target = match &t.target {
        TriggerTarget::Instruction(text) => Target::Instruction(text.clone()),
        TriggerTarget::Tool { tool, args } => Target::Tool {
            tool: tool.clone(),
            args: JsonPayload(canonical_json(&Value::Object(args.clone()))),
        },
    };
    Trigger {
        id: t.id.clone(),
        on,
        order: t.order,
        conditions: t
            .matches
            .iter()
            .map(|Match { path, value }| (path.clone(), JsonPayload(canonical_json(value))))
            .collect(),
        input: t.input.clone(),
        private: t.private,
        private_pass: t.private_pass,
        target,
        preapproved: t.preapproved.clone(),
        human_approval: t.human_approval.clone(),
    }
}

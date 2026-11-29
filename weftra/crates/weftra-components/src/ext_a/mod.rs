//! Slice (a) components: data, processing, logic, flow control, helpers, agents (spec 10, 1.6.1). Owner: S1.
//!
//! | Key | Display name | Backing |
//! |---|---|---|
//! | `MockDataGenerator` | Mock Data | seeded generator (`data.rs`) |
//! | `Webhook` | Webhook | request body injected by the server as `data` (`data.rs`) |
//! | `InboundWebhookTrigger` | Inbound Webhook | trigger event input; server fires it (`data.rs`) |
//! | `ScheduleTrigger` | Schedule | cron + IANA zone validation; server fires it (`data.rs`) |
//! | `HumanInput` | Human Input | engine pause / resume (`flow_controls.rs`) |
//! | `Notify` | Notify | graph context + `activate_state` (`flow_controls.rs`) |
//! | `Listen` | Listen | graph context state vertex (`flow_controls.rs`) |
//! | `FlowTool` | Flow as Tool (legacy) | core `FlowTool` through the host `FlowLoader` (`flow_controls.rs`) |
//! | `MergeFlows` | Merge Flows | fan-in (`flow_controls.rs`) |
//! | `AlterMetadata` | Alter Metadata (legacy) | (`processing.rs`) |
//! | `CreateData` | Create Data (legacy) | dynamic `field_<n>_key` inputs (`processing.rs`) |
//! | `CreateList` | Create List (legacy) | (`processing.rs`) |
//! | `DataFrameOperations` | Table Operations (legacy) | `ops.rs` table operations |
//! | `DataOperations` | JSON Operations (legacy) | `ops.rs` JSON operations, `jq.rs` |
//! | `DynamicCreateData` | Dynamic Create Data | table-defined `dynamic_<name>` inputs (`processing.rs`) |
//! | `ExtractaKey` | Extract Key (legacy) | (`processing.rs`) |
//! | `FilterDataValues` | Filter Values (legacy) | (`processing.rs`) |
//! | `MergeDataComponent` | Combine Data (legacy) | (`processing.rs`) |
//! | `Operations` | Data Operations | Text / JSON / Table operations, dynamic outputs (`processing.rs`, `ops.rs`) |
//! | `OutputParser` | Output Parser (legacy) | CSV format instructions (`processing.rs`) |
//! | `ParseDataFrame` | Parse DataFrame (legacy) | (`processing.rs`) |
//! | `ParseJSONData` | Parse JSON (legacy) | jq subset (`jq.rs`) |
//! | `UpdateData` | Update Data (legacy) | dynamic `field_<n>_key` inputs (`processing.rs`) |
//! | `BatchRunComponent` | Batch Run | one model call per row (`llm_ops.rs`) |
//! | `SmartRouter` | Smart Router | LLM categorisation, dynamic outputs (`llm_ops.rs`) |
//! | `LLMSelectorComponent` | LLM Selector | judge model + OpenRouter specs over `HttpTransport` (`llm_ops.rs`) |
//! | `GuardrailValidator` | Guardrails (Legacy) | LLM YES/NO checks + heuristics (`llm_ops.rs`) |
//! | `GuardrailValidatorV2` | Guardrails | rules (`nexura-guardrails` PII / injection + patterns) and / or AI checks (`llm_ops.rs`) |
//! | `ToolCallingAgent` | Tool Calling Agent | `nexura-agents` `Runner` (`agents.rs`) |
//! | `OpenAIToolsAgent` | OpenAI Tools Agent | `nexura-agents` `Runner` (`agents.rs`) |
//! | `OpenAPIAgent` | OpenAPI Agent | `nexura-tools` `OpenApiToolset` + `Runner` (`agents.rs`) |
//! | `SQLAgent` | SQLAgent | read-only SQL tools over `nexura-connectors` + `Runner` (`agents.rs`) |

use weftra_core::ComponentRegistry;

use crate::options::BuiltinOptions;

pub mod agents;
pub mod data;
pub mod flow_controls;
pub(crate) mod jq;
pub mod llm_ops;
pub(crate) mod ops;
pub mod processing;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_templates;

/// Every key registered by this slice (tests compare it with spec 10, 1.6.1).
pub const KEYS: &[&str] = &[
    "MockDataGenerator",
    "Webhook",
    "InboundWebhookTrigger",
    "ScheduleTrigger",
    "HumanInput",
    "Notify",
    "Listen",
    "FlowTool",
    "MergeFlows",
    "AlterMetadata",
    "CreateData",
    "CreateList",
    "DataFrameOperations",
    "DataOperations",
    "DynamicCreateData",
    "ExtractaKey",
    "FilterDataValues",
    "MergeDataComponent",
    "Operations",
    "OutputParser",
    "ParseDataFrame",
    "ParseJSONData",
    "UpdateData",
    "BatchRunComponent",
    "SmartRouter",
    "LLMSelectorComponent",
    "GuardrailValidator",
    "GuardrailValidatorV2",
    "ToolCallingAgent",
    "OpenAIToolsAgent",
    "OpenAPIAgent",
    "SQLAgent",
];

/// Register the slice's components (called by [`crate::builtin_registry`] when the `ext-a` feature is on).
pub(crate) fn register(r: &mut ComponentRegistry, opts: &BuiltinOptions) {
    r.register(data::MockDataGenerator).register(data::Webhook::new(opts.clone())).register(data::InboundWebhookTrigger).register(data::ScheduleTrigger);
    r.register(flow_controls::HumanInput).register(flow_controls::Notify).register(flow_controls::Listen).register(flow_controls::FlowTool::new(opts.clone())).register(flow_controls::MergeFlows);
    r.register(processing::AlterMetadata)
        .register(processing::CreateData)
        .register(processing::CreateList)
        .register(processing::DataFrameOperations)
        .register(processing::DataOperations)
        .register(processing::DynamicCreateData)
        .register(processing::ExtractaKey)
        .register(processing::FilterDataValues)
        .register(processing::MergeDataComponent)
        .register(processing::Operations)
        .register(processing::OutputParser)
        .register(processing::ParseDataFrame)
        .register(processing::ParseJSONData)
        .register(processing::UpdateData);
    r.register(llm_ops::BatchRun::new(opts.clone()))
        .register(llm_ops::SmartRouter::new(opts.clone()))
        .register(llm_ops::LlmSelector::new(opts.clone()))
        .register(llm_ops::GuardrailValidator::new(opts.clone()))
        .register(llm_ops::GuardrailValidatorV2::new(opts.clone()));
    r.register(agents::ToolCallingAgent::new(opts.clone())).register(agents::OpenAIToolsAgent::new(opts.clone())).register(agents::OpenAPIAgent::new(opts.clone())).register(agents::SQLAgent::new(opts.clone()));
    // display-name aliases seen in exports
    r.register_alias("Combine Data", "MergeDataComponent").register_alias("Parse JSON", "ParseJSONData").register_alias("Data Operations", "Operations");
}

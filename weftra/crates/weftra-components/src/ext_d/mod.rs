//! Slice (d) components: tools, integrations, search, SaaS APIs (spec 10, 1.6.4, except media). Owner: S3.
//!
//! | Key | Display name | Backing |
//! |---|---|---|
//! | `UnifiedWebSearch` | Web Search | DuckDuckGo HTML, Google News RSS, RSS (`search.rs`) |
//! | `NewsSearch`, `RSSReaderSimple` (legacy) | News Search, RSS Reader | Google News RSS, RSS/Atom |
//! | `DuckDuckGoSearchComponent` | DuckDuckGo Search | DuckDuckGo HTML (`nexura_tools::SearchProvider`) |
//! | `ArXivComponent` | arXiv | arXiv Atom API |
//! | `GoogleSerperAPICore`, `GoogleSerperAPI` (legacy tool) | Google Serper API | Serper REST |
//! | `GoogleSearchAPICore`, `GoogleSearchAPI` (legacy tool) | Google Search API | Programmable Search `customsearch/v1` |
//! | `SearchComponent`, `SearchAPI` (legacy tool) | SearchApi | SearchApi.io REST |
//! | `Serp`, `SerpAPI` (legacy tool) | Serp Search API | SerpApi REST |
//! | `SerpingApiSearchComponent`, `SerplySearchComponent` | Serping / Serply | REST |
//! | `SearXNGTool` | SearXNG Search | SearXNG JSON API |
//! | `WikipediaComponent`, `WikipediaAPI` (legacy tool) | Wikipedia | MediaWiki API |
//! | `WikidataComponent`, `WikidataAPI` (legacy tool) | Wikidata | `wbsearchentities` |
//! | `WolframAlphaAPI` | WolframAlpha API | Wolfram|Alpha LLM API |
//! | `ConfluentContextEngine`, `WatsonxDataMCP` | MCP presets | Streamable HTTP / SSE MCP (`mcp_presets.rs`) |
//! | `SQLDatabase` | SQLDatabase | connection handle (redacted URI) |
//! | `WatsonxDataPresto` | IBM watsonx.data Presto | Presto REST client protocol |
//! | `A2AAgent` | A2A Agent | `nexura-a2a` client (External) / `FlowLoader::list_a2a` (Internal) |
//! | `NotionSearch`, `NotionListPages`, `NotionPageCreator`, `NotionPageUpdate`, `NotionUserList`, `NotionDatabaseProperties`, `NotionPageContent`, `AddContentToPage` | Notion | Notion REST API (`notion.rs`) |
//! | `TavilySearchComponent`, `TavilyExtractComponent`, `ExaSearch`, `FirecrawlScrapeApi`/`MapApi`/`SearchApi`/`CrawlApi`, `AgentQL`, `ApifyActors`, `SpiderTool`, `GleanSearchAPIComponent`, `Confluence`, `FigraniumExecuteTask`/`ListTasks`/`ListExecutions` | web data APIs | REST (`scrape.rs`) |
//! | `HomeAssistantControl`, `ListHomeAssistantStates`, `PlivoLookupNumberComponent`, `PlivoMakeCallComponent`, `PlivoSendSMSComponent`, `OlivyaComponent`, `Combinatorial Reasoner`, `LangWatchEvaluator`, `YouTubeChannelComponent`, `YouTubeCommentsComponent`, `YouTubeSearchComponent`, `YouTubeTrendingComponent`, `YouTubeVideoDetailsComponent` | misc REST APIs | (`misc.rs`) |
//! | `SlackPostAsApp`, `SlackSendAsUser`, `SlackAddReaction`, `SlackCanvas`, `SlackListChannelMembers`, `SlackReadThread`, `SlackSearch` | Slack | Slack Web API (`slack.rs`) |
//! | `GmailSendComponent`, `GoogleCalendarCreateComponent`, `GoogleCalendarListComponent`, `GoogleDriveListComponent`, `GoogleDriveFetchComponent`, `BigQueryExecutor` | Google | Gmail / Calendar / Drive / BigQuery REST (`google.rs`) |
//! | `OutlookSendMail`, `OutlookSearchMail`, `OutlookCalendarListEvents`, `OutlookCalendarCreateEvent`, `SharePointListItems`, `SharePointFetchItem`, `TeamsPostChannelMessage`, `TeamsPostChatMessage` | Microsoft | Microsoft Graph v1.0 (`microsoft.rs`) |
//! | `AstraDBDataAPI`, `AstraDBTool` (legacy) | Astra DB Data API | Data API JSON commands (`astra.rs`) |
//! | `s3bucketuploader` | S3 Bucket Uploader | S3 `PutObject` with SigV4 (`s3.rs`) |
//! | `MCPSse`, `MCPStdio` | aliases of `MCPTools` | |

use weftra_core::ComponentRegistry;

use crate::options::BuiltinOptions;

#[cfg(feature = "integrations")]
pub(crate) mod kit;
#[cfg(all(feature = "integrations", feature = "a2a"))]
mod a2a;
#[cfg(all(feature = "integrations", feature = "mcp"))]
mod mcp_presets;
#[cfg(feature = "integrations")]
mod astra;
#[cfg(feature = "integrations")]
mod google;
#[cfg(feature = "integrations")]
mod microsoft;
#[cfg(feature = "integrations")]
mod misc;
#[cfg(feature = "integrations")]
mod notion;
#[cfg(feature = "integrations")]
mod s3;
#[cfg(feature = "integrations")]
mod scrape;
#[cfg(feature = "integrations")]
mod search;
#[cfg(feature = "integrations")]
mod slack;
#[cfg(feature = "integrations")]
mod sql;
#[cfg(feature = "integrations")]
pub(crate) mod xml;

#[cfg(all(test, feature = "integrations", feature = "mcp", feature = "a2a", feature = "vertex", feature = "sql"))]
mod tests;
#[cfg(all(test, feature = "integrations", feature = "mcp", feature = "a2a", feature = "vertex"))]
mod tests_templates;

/// Register the slice's components (called by [`crate::builtin_registry`] when the `ext-d` feature is on).
#[allow(unused_variables)]
pub(crate) fn register(r: &mut ComponentRegistry, opts: &BuiltinOptions) {
    #[cfg(feature = "integrations")]
    search::register(r, opts);
    #[cfg(feature = "integrations")]
    scrape::register(r, opts);
    #[cfg(feature = "integrations")]
    notion::register(r, opts);
    #[cfg(feature = "integrations")]
    misc::register(r, opts);
    #[cfg(feature = "integrations")]
    slack::register(r, opts);
    #[cfg(feature = "integrations")]
    google::register(r, opts);
    #[cfg(feature = "integrations")]
    astra::register(r, opts);
    #[cfg(feature = "integrations")]
    s3::register(r, opts);
    #[cfg(feature = "integrations")]
    microsoft::register(r, opts);
    #[cfg(feature = "integrations")]
    sql::register(r, opts);
    #[cfg(all(feature = "integrations", feature = "mcp"))]
    mcp_presets::register(r, opts);
    #[cfg(all(feature = "integrations", feature = "a2a"))]
    a2a::register(r, opts);
    // deprecated MCP components of old exports resolve to MCPTools (spec 10, 1.7)
    #[cfg(feature = "mcp")]
    {
        r.register_alias("MCPSse", "MCPTools");
        r.register_alias("MCPStdio", "MCPTools");
    }
}

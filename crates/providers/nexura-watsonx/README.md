# nexura-watsonx

IBM watsonx.ai client for the Nexura framework (no SDK; HTTP through `nexura_core::http::HttpTransport`).

* `WatsonxChat` implements `ChatModel` (`generate` + `stream`): `POST {base}/ml/v1/text/chat?version=..` and `/text/chat_stream` (SSE),
  deployed models (`deployment/<id>`) use `/ml/v1/deployments/{id}/text/chat[_stream]` without `model_id`/project/space.
  Tools (`additionalProperties` and `strict` stripped, `tool_choice_option` for auto/none/required, `tool_choice` for a named tool),
  JSON-schema response format, image attachments, usage, reasoning content.
* `WatsonxEmbeddings` implements `EmbeddingModel`: `POST {base}/ml/v1/text/embeddings?version=..` (`inputs`, `parameters.truncate_input_tokens`, batched).
* Auth: IBM Cloud IAM API-key exchange (`POST https://iam.cloud.ibm.com/identity/token`, form `grant_type=urn:ibm:params:oauth:grant-type:apikey&apikey=..`),
  token cached until one minute before expiry, refreshed automatically, a single exchange shared by concurrent callers, a 401 drops the token and retries once;
  or a pre-issued bearer `token`; or Cloud Pak for Data `Authorization: ZenApiKey <key>`.

## Configuration

```rust
let m = WatsonxChat::new(
    WatsonxConfig::builder("ibm/granite-3-8b-instruct")
        .region("us-south")                  // or .base_url("https://...") / WATSONX_URL
        .api_key("<ibm cloud api key>")      // or WATSONX_API_KEY
        .project_id("<project>")             // or .space_id(..)
        .timeout(Duration::from_secs(120))
        .build()?,
);
```

Env: base URL `WATSONX_API_BASE` | `WATSONX_URL` | `WX_URL` | `WML_URL`, or region `WATSONX_REGION` | `WX_REGION` (-> `https://{region}.ml.cloud.ibm.com`);
credentials `WATSONX_TOKEN`, `WX_API_KEY` | `WATSONX_API_KEY` | `WATSONX_APIKEY`, `WATSONX_ZENAPIKEY`; `WATSONX_IAM_URL`;
`WATSONX_PROJECT_ID` | `WX_PROJECT_ID`; `WATSONX_DEPLOYMENT_SPACE_ID` | `WATSONX_SPACE_ID` | `WX_SPACE_ID`. (LiteLLM also reads the bare `PROJECT_ID`, `SPACE_ID`, `REGION`; those are
too generic and intentionally not read.) Default `version` is `2024-03-13` (override `.api_version`). `max_tokens` is sent by default; `.use_max_completion_tokens(true)` sends the
documented replacement `max_completion_tokens`.

## Not implemented

`/ml/v1/text/generation` (`watsonx_text`, model-specific prompt templates), `/ml/v1/text/rerank`, audio transcription, guided decoding / moderations request fields (pass through `GenerationRequest::extra`).

## Verified with mocks / not live

Verified with `MockTransport`: IAM request (URL, form encoding), Bearer / ZenApiKey headers, chat/stream/embeddings URLs with `version`, JSON bodies, token caching, refresh in the last minute,
one exchange under 8 concurrent calls, 401 retry, tool loop, SSE streaming, deployment paths, error mapping and redaction of the API key / bearer token.
The IBM docs page documents request fields only; the response/SSE shape, the non-deployment chat path, the IAM exchange details and the default `version` date come from the LiteLLM reference
and were not confirmed against IBM docs text. Not exercised live.

Docs: <https://cloud.ibm.com/apidocs/watsonx-ai>, <https://cloud.ibm.com/docs/account?topic=account-iamtoken_from_apikey>.

export interface SnippetOpts {
  origin: string;
  flowId: string;
  /** send the x-api-key header (server started with --require-api-key) */
  withKey?: boolean;
}

export function curlSnippet({ origin, flowId, withKey }: SnippetOpts): string {
  const key = withKey ? `  -H 'x-api-key: $WEFTRA_API_KEY' \\\n` : "";
  return `curl -X POST '${origin}/api/v1/run/${flowId}' \\
  -H 'Content-Type: application/json' \\
${key}  -d '{"input_value": "Hello", "input_type": "chat", "output_type": "chat", "session_id": "my-session"}'`;
}

export function pythonSnippet({ origin, flowId, withKey }: SnippetOpts): string {
  return `import requests

url = "${origin}/api/v1/run/${flowId}"
payload = {
    "input_value": "Hello",
    "input_type": "chat",
    "output_type": "chat",
    "session_id": "my-session",
}
headers = {"Content-Type": "application/json"${withKey ? `, "x-api-key": "<YOUR_API_KEY>"` : ""}}

response = requests.post(url, json=payload, headers=headers, timeout=120)
response.raise_for_status()
print(response.json())`;
}

export function jsSnippet({ origin, flowId, withKey }: SnippetOpts): string {
  return `const response = await fetch("${origin}/api/v1/run/${flowId}", {
  method: "POST",
  headers: { "Content-Type": "application/json"${withKey ? `, "x-api-key": "<YOUR_API_KEY>"` : ""} },
  body: JSON.stringify({
    input_value: "Hello",
    input_type: "chat",
    output_type: "chat",
    session_id: "my-session",
  }),
});
if (!response.ok) throw new Error(await response.text());
console.log(await response.json());`;
}

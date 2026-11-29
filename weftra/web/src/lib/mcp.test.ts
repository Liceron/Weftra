import { describe, expect, it } from "vitest";
import { hasMaskedSecrets, parseMcpConfig } from "./mcp";

describe("parseMcpConfig", () => {
  it("accepts one server under the given name", () => {
    const r = parseMcpConfig('{"url": "https://mcp.example.com/mcp", "headers": {"Authorization": "Bearer x"}}', " search ");
    expect(r.error).toBeUndefined();
    expect(r.entries[0][0]).toBe("search");
    expect(r.entries[0][1].url).toBe("https://mcp.example.com/mcp");
  });

  it("accepts a client config with several servers", () => {
    const r = parseMcpConfig('{"mcpServers": {"fs": {"command": "uvx", "args": ["mcp-server-fs"]}, "web": {"url": "http://h/mcp"}}}', "");
    expect(r.entries.map((e) => e[0])).toEqual(["fs", "web"]);
  });

  it("rejects invalid input with a message", () => {
    expect(parseMcpConfig("{", "x").error).toMatch(/Invalid JSON/);
    expect(parseMcpConfig("[]", "x").error).toBeDefined();
    expect(parseMcpConfig('{"foo": 1}', "x").error).toMatch(/url/);
    expect(parseMcpConfig('{"url": "http://h"}', "").error).toMatch(/name/);
  });

  it("detects masked credentials", () => {
    expect(hasMaskedSecrets({ headers: { Authorization: "********" } })).toBe(true);
    expect(hasMaskedSecrets({ url: "http://h" })).toBe(false);
  });
});

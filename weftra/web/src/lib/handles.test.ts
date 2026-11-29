import { describe, expect, it } from "vitest";
import { decodeSource, decodeTarget, edgeId, encodeHandle, normalizeEdgeHandles, sameHandle } from "./handles";

const sh = { dataType: "ChatInput", id: "ChatInput-b6UCc", name: "message", output_types: ["Message"] };
const th = { fieldName: "input_value", id: "LM-FLeYF", inputTypes: ["Message"], type: "str" };

describe("handles", () => {
  it("encodes with sorted keys and oe escapes, matching Langflow", () => {
    expect(encodeHandle(sh)).toBe(
      "{œdataTypeœ:œChatInputœ,œidœ:œChatInput-b6UCcœ,œnameœ:œmessageœ,œoutput_typesœ:[œMessageœ]}",
    );
    expect(encodeHandle(th)).toBe(
      "{œfieldNameœ:œinput_valueœ,œidœ:œLM-FLeYFœ,œinputTypesœ:[œMessageœ],œtypeœ:œstrœ}",
    );
  });
  it("round-trips", () => {
    expect(decodeSource(encodeHandle(sh))).toEqual(sh);
    expect(decodeTarget(encodeHandle(th))).toEqual(th);
  });
  it("round-trips values containing quotes and the escape char", () => {
    const h = { dataType: 'we"ird', id: "x-1", name: "n", output_types: ["A"] };
    const enc = encodeHandle(h);
    // an embedded quote is JSON-escaped (backslash-quote) and then the quote becomes œ
    expect(decodeSource(enc)?.id).toBe("x-1");
    expect(decodeSource(enc)?.dataType).toBe('we"ird');
  });
  it("decodes python-spaced handles and compares equal", () => {
    const spaced =
      "{œdataTypeœ: œChatInputœ, œidœ: œChatInput-b6UCcœ, œnameœ: œmessageœ, œoutput_typesœ: [œMessageœ]}";
    expect(decodeSource(spaced)).toEqual(sh);
    expect(sameHandle(spaced, encodeHandle(sh))).toBe(true);
    expect(sameHandle(spaced, encodeHandle(th))).toBe(false);
  });
  it("returns null on garbage", () => {
    expect(decodeSource("not json")).toBeNull();
  });
  it("builds edge ids", () => {
    expect(edgeId("A-1", sh, "B-2", th)).toBe(`xy-edge__A-1${encodeHandle(sh)}-B-2${encodeHandle(th)}`);
  });

  it("normalises Langflow-spaced edge handles so the canvas can draw them", () => {
    const spaced = "{œdataTypeœ: œChatInputœ, œidœ: œChatInput-1œ, œnameœ: œmessageœ, œoutput_typesœ: [œMessageœ]}";
    const [e] = normalizeEdgeHandles([{ id: "e", sourceHandle: spaced, targetHandle: "not json" }]);
    expect(e.sourceHandle).toBe(encodeHandle({ dataType: "ChatInput", id: "ChatInput-1", name: "message", output_types: ["Message"] }));
    expect(e.targetHandle).toBe("not json");
    const same = { id: "f", sourceHandle: e.sourceHandle, targetHandle: null };
    expect(normalizeEdgeHandles([same])[0]).toBe(same);
  });
});

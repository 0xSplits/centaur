const modelId = String.raw`[A-Za-z0-9][A-Za-z0-9._/-]*`;
const naturalOverride = new RegExp(
  String.raw`^use[ \t]+(?:(?:(${modelId})[ \t]+with[ \t]+)?([a-z]+)[ \t]+reasoning|model[ \t]+(${modelId}))[ \t]*:`,
  "i",
);
const flag = /^(--model|-rsn)(?:[ \t]*=[ \t]*|[ \t]+)(\S+)(?=\s|$)/;
const validModel = new RegExp(`^${modelId}$`);
const efforts = new Set([
  "none",
  "minimal",
  "low",
  "medium",
  "high",
  "xhigh",
  "max",
  "ultra",
]);

export type TurnOverrides = { model?: string; reasoning?: string };

/** Read controls only from the start of a prompt, never from quoted or pasted text. */
export function parseTurnPrompt(
  text: string,
): (TurnOverrides & { text: string }) | undefined {
  let prompt = text.trimStart();
  const natural = naturalOverride.exec(prompt);
  if (natural) {
    const [, modelWithEffort, effort, modelOnly] = natural;
    const reasoning = effort?.toLowerCase();
    const task = prompt.slice(natural[0].length).trimStart();
    if (!task || (reasoning && !efforts.has(reasoning))) return;
    return { text: task, model: modelWithEffort ?? modelOnly, reasoning };
  }

  const overrides: TurnOverrides = {};
  while (/^(?:--model|-rsn)(?:[ \t=]|$)/.test(prompt)) {
    const match = flag.exec(prompt);
    const name = match?.[1];
    const value = match?.[2];
    if (!match || !value) return;
    if (name === "--model") {
      if (!validModel.test(value)) return;
      overrides.model = value;
    } else {
      const reasoning = value.toLowerCase();
      if (!efforts.has(reasoning)) return;
      overrides.reasoning = reasoning;
    }
    prompt = prompt.slice(match[0].length).trimStart();
  }
  if (prompt && (overrides.model || overrides.reasoning)) {
    return { text: prompt, ...overrides };
  }
}

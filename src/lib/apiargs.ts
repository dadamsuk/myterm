/** Arguments of control API commands (remote.ts): declared types, and the
 *  conversion of query-string text to them. */

export class ApiError extends Error {
  constructor(
    message: string,
    public status = 400,
  ) {
    super(message);
  }
}

export type ParamType = "string" | "number" | "boolean" | "string[]";

export interface Param {
  type: ParamType;
  description: string;
  required?: boolean;
  enum?: string[];
  default?: unknown;
}

export type Args = Record<string, unknown>;

// ---------------------------------------------------------------------------
// Arguments

/** Query-string arguments arrive as text; turn them into what the command
 *  declares, and refuse names it does not know so typos are not ignored. */
export function coerceArgs(cmd: { name: string; params?: Record<string, Param> }, raw: Args): Args {
  const params = cmd.params ?? {};
  const out: Args = {};
  for (const [k, v] of Object.entries(raw)) {
    const p = params[k];
    if (!p) {
      const known = Object.keys(params);
      throw new ApiError(`${cmd.name} has no argument "${k}"${known.length ? `; it takes: ${known.join(", ")}` : ""}`);
    }
    out[k] = coerce(cmd.name, k, p, v);
  }
  for (const [k, p] of Object.entries(params)) {
    if (out[k] === undefined || out[k] === "") {
      if (p.required) throw new ApiError(`${cmd.name} needs "${k}": ${p.description}`);
      if (p.default !== undefined) out[k] = p.default;
      else delete out[k];
    }
  }
  return out;
}

function coerce(cmd: string, k: string, p: Param, v: unknown): unknown {
  if (v === null || v === undefined) return undefined;
  const bad = () => new ApiError(`${cmd}: "${k}" should be ${p.type}${p.enum ? ` (one of ${p.enum.join(", ")})` : ""}`);
  switch (p.type) {
    case "number": {
      const n = typeof v === "number" ? v : typeof v === "string" && v.trim() !== "" ? Number(v) : NaN;
      if (!Number.isFinite(n)) throw bad();
      return n;
    }
    case "boolean":
      if (typeof v === "boolean") return v;
      if (typeof v === "string" && /^(true|1|yes|on)$/i.test(v)) return true;
      if (typeof v === "string" && /^(false|0|no|off)$/i.test(v)) return false;
      if (v === "") return undefined;
      throw bad();
    case "string[]":
      if (Array.isArray(v) && v.every((x) => typeof x === "string")) return v;
      // In a query string: comma-separated.
      if (typeof v === "string") return v.split(",").map((x) => x.trim()).filter(Boolean);
      throw bad();
    default: {
      if (typeof v !== "string" && typeof v !== "number") throw bad();
      const s = String(v);
      if (p.enum && s !== "" && !p.enum.includes(s)) throw bad();
      return s;
    }
  }
}


type NativeImage = { type: "image"; media_type: string; data: string };
declare const tools: {
  /** Run a bash command. Captures stdout and stderr separately along with the exit code. Each call is independent — shell state (variables, cwd) does not persist between calls. Chain with `&&` or `;` inside a single command when you need sequential steps. stdin is closed. Output cap: 32 KiB each on stdout and stderr; excess is truncated with a `… [output truncated]` notice. If you need more, refine the command (head/tail/grep before piping back). Default timeout 120 s, max 600 s. On timeout the command and any background processes it started are killed, partial output is returned, and `timed_out` is true. Background processes still running when the command exits are left running, and their output after that point is not captured. */
  "bash"(args: { /** Shell command to execute via `bash -c`. */ "command": string; /** Hard timeout in milliseconds. Default 120000 (2 min); max 600000 (10 min). */ "timeout_ms"?: number }): Promise<unknown /* singleton value or ordered mixed array; no output schema */>;
  /** Harmless local feasibility fixture */
  "echo"(args: { "text": string }): Promise<unknown /* singleton value or ordered mixed array; no output schema */>;
  /** Harmless local feasibility fixture */
  "deny"(args: Record<string, unknown>): Promise<unknown /* singleton value or ordered mixed array; no output schema */>;
  /** Harmless local feasibility fixture */
  "slow"(args: Record<string, unknown>): Promise<unknown /* singleton value or ordered mixed array; no output schema */>;
  /** Harmless local feasibility fixture */
  "fail"(args: Record<string, unknown>): Promise<unknown /* singleton value or ordered mixed array; no output schema */>;
  /** Harmless local feasibility fixture */
  "large"(args: Record<string, unknown>): Promise<unknown /* singleton value or ordered mixed array; no output schema */>;
  /** Harmless local feasibility fixture */
  "image"(args: Record<string, unknown>): Promise<unknown /* singleton value or ordered mixed array; no output schema */>;
  /** Harmless local feasibility fixture */
  "structured"(args: Record<string, unknown>): Promise<{ "value": number; "tags": Array<string> } | Array<number>>;
  /** Harmless local feasibility fixture */
  "null"(args: Record<string, unknown>): Promise<unknown /* singleton value or ordered mixed array; no output schema */>;
  /** Harmless local feasibility fixture */
  "empty"(args: Record<string, unknown>): Promise<unknown /* singleton value or ordered mixed array; no output schema */>;
  /** Harmless local feasibility fixture */
  "mixed"(args: Record<string, unknown>): Promise<unknown /* singleton value or ordered mixed array; no output schema */>;
  /** Harmless local feasibility fixture */
  "wrapper"(args: Record<string, unknown>): Promise<unknown /* singleton value or ordered mixed array; no output schema */>;
  /** re-entry alias fixture */
  "alias"(args: Record<string, unknown>): Promise<unknown /* singleton value or ordered mixed array; no output schema */>;
  /** Harmless local feasibility fixture */
  "cancel_fail"(args: Record<string, unknown>): Promise<unknown /* singleton value or ordered mixed array; no output schema */>;
  /** Harmless local feasibility fixture */
  "journal_fail"(args: Record<string, unknown>): Promise<unknown /* singleton value or ordered mixed array; no output schema */>;
  /** Harmless local feasibility fixture */
  "shutdown_fail"(args: Record<string, unknown>): Promise<unknown /* singleton value or ordered mixed array; no output schema */>;
  /** Harmless local feasibility fixture */
  "huge_error"(args: Record<string, unknown>): Promise<unknown /* singleton value or ordered mixed array; no output schema */>;
  /** Harmless local feasibility fixture */
  "hidden"(args: Record<string, unknown>): Promise<unknown /* singleton value or ordered mixed array; no output schema */>;
};
declare function callTool(name: string, args: unknown): Promise<unknown>;
declare function text(value: unknown): void;
declare function image(result: NativeImage): void;

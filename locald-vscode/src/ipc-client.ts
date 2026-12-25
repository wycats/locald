import { createConnection } from "node:net";
import type {
  IpcError,
  IpcErrorCode,
  IpcRequest,
  IpcResponse,
} from "./generated/wire-types.js";

export type { IpcError, IpcErrorCode, IpcRequest, IpcResponse };

const DEFAULT_IPC_SOCKET_PATH = "/tmp/locald.sock";
const DEFAULT_IPC_TIMEOUT_MS = 10_000;

export type UnitResponseVariant = Extract<IpcResponse, string>;
type NonErrorObjectResponse = Exclude<IpcResponse, string | { Error: IpcError }>;
export type ObjectResponseVariant = NonErrorObjectResponse extends infer R
  ? R extends Record<string, unknown>
    ? Extract<keyof R, string>
    : never
  : never;
export type IpcResponseVariant = UnitResponseVariant | ObjectResponseVariant;
export type IpcResponsePayload<K extends IpcResponseVariant> =
  K extends UnitResponseVariant
    ? void
    : K extends ObjectResponseVariant
      ? Extract<NonErrorObjectResponse, Record<K, unknown>>[K]
      : never;

export function resolveIpcSocketPath(
  env: NodeJS.ProcessEnv = process.env,
): string {
  const configured = env.LOCALD_SOCKET?.trim();
  return configured || DEFAULT_IPC_SOCKET_PATH;
}

export class DaemonUnavailableError extends Error {
  constructor(socketPath: string, cause: NodeJS.ErrnoException) {
    super(`locald daemon socket ${socketPath} unavailable: ${cause.message}`);
    this.name = "DaemonUnavailableError";
  }
}

export function isDaemonUnavailableError(error: unknown): boolean {
  return error instanceof DaemonUnavailableError;
}

export class IpcProtocolError extends Error {
  readonly code: IpcErrorCode;
  readonly nextStep: string | undefined;

  constructor(code: IpcErrorCode, message: string, nextStep?: string) {
    const suffix = nextStep ? ` (${nextStep})` : "";
    super(`${message}${suffix}`);
    this.name = "IpcProtocolError";
    this.code = code;
    this.nextStep = nextStep;
  }
}

export interface IpcRequestOptions {
  socketPath?: string;
  timeoutMs?: number;
}

function sendRawIpcRequest(
  request: IpcRequest,
  options: IpcRequestOptions = {},
): Promise<string> {
  const socketPath = options.socketPath ?? resolveIpcSocketPath();
  const timeoutMs = options.timeoutMs ?? DEFAULT_IPC_TIMEOUT_MS;

  return new Promise((resolve, reject) => {
    const socket = createConnection({ path: socketPath });
    const chunks: Buffer[] = [];
    let settled = false;

    const finish = (callback: () => void) => {
      if (settled) {
        return;
      }
      settled = true;
      if (timer) {
        clearTimeout(timer);
      }
      socket.destroy();
      callback();
    };

    const timer =
      timeoutMs > 0
        ? setTimeout(() => {
            finish(() => {
              reject(
                new Error(
                  `locald IPC request timed out after ${timeoutMs}ms on ${socketPath}`,
                ),
              );
            });
          }, timeoutMs)
        : undefined;

    socket.on("connect", () => {
      socket.write(JSON.stringify(request), "utf8");
      socket.end();
    });

    socket.on("data", (chunk: Buffer) => {
      chunks.push(chunk);
    });

    socket.on("end", () => {
      const raw = Buffer.concat(chunks).toString("utf8");
      finish(() => resolve(raw));
    });

    socket.on("error", (error: NodeJS.ErrnoException) => {
      if (error.code === "ENOENT" || error.code === "ECONNREFUSED") {
        finish(() => reject(new DaemonUnavailableError(socketPath, error)));
        return;
      }
      finish(() => {
        reject(new Error(`locald IPC error on ${socketPath}: ${error.message}`));
      });
    });
  });
}

export async function sendIpcRequest(
  request: IpcRequest,
  options: IpcRequestOptions = {},
): Promise<IpcResponse> {
  const socketPath = options.socketPath ?? resolveIpcSocketPath();
  const raw = (await sendRawIpcRequest(request, options)).trim();
  if (!raw) {
    throw new Error(`locald IPC socket ${socketPath} closed without a response`);
  }
  try {
    return JSON.parse(raw) as IpcResponse;
  } catch (error) {
    throw new Error(
      `invalid locald IPC JSON response: ${error instanceof Error ? error.message : String(error)}`,
    );
  }
}

export async function sendIpcNdjsonRequest<TLine>(
  request: IpcRequest,
  options: IpcRequestOptions = {},
): Promise<TLine[]> {
  const raw = await sendRawIpcRequest(request, options);
  const lines = raw
    .split("\n")
    .map((line) => line.trim())
    .filter((line) => line.length > 0);
  const records: TLine[] = [];
  for (const line of lines) {
    let parsed: unknown;
    try {
      parsed = JSON.parse(line);
    } catch (error) {
      throw new Error(
        `invalid locald IPC NDJSON record: ${error instanceof Error ? error.message : String(error)}`,
      );
    }
    throwIfIpcError(parsed);
    records.push(parsed as TLine);
  }
  return records;
}

function throwIfIpcError(response: unknown): void {
  if (!response || typeof response !== "object") {
    return;
  }
  const record = response as Record<string, unknown>;
  if (typeof record.Error === "string") {
    throw new IpcProtocolError("internal", record.Error);
  }
  if (record.Error && typeof record.Error === "object") {
    const err = record.Error as Record<string, unknown>;
    const code = (
      typeof err.code === "string" ? err.code : "internal"
    ) as IpcErrorCode;
    const message =
      typeof err.message === "string"
        ? err.message
        : JSON.stringify(record.Error);
    const nextStep =
      typeof err.next_step === "string" && err.next_step.length > 0
        ? err.next_step
        : undefined;
    throw new IpcProtocolError(code, message, nextStep);
  }
}

export function unwrapIpcResponse<K extends IpcResponseVariant>(
  response: IpcResponse,
  expectedVariant: K,
): IpcResponsePayload<K> {
  if (typeof response === "string") {
    if (response === expectedVariant) {
      return undefined as IpcResponsePayload<K>;
    }
    throw new Error(`unexpected locald IPC response: ${response}`);
  }
  if (response && typeof response === "object") {
    throwIfIpcError(response);
    const record = response as Record<string, unknown>;
    if (expectedVariant in record) {
      return record[expectedVariant] as IpcResponsePayload<K>;
    }
  }
  throw new Error(
    `unexpected locald IPC response; expected ${expectedVariant}`,
  );
}

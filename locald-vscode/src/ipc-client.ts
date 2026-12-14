import { createConnection } from "node:net";

const DEFAULT_IPC_SOCKET_PATH = "/tmp/locald.sock";
const DEFAULT_IPC_TIMEOUT_MS = 10_000;

export function resolveIpcSocketPath(
  env: NodeJS.ProcessEnv = process.env,
): string {
  const configured = env.LOCALD_SOCKET?.trim();
  return configured || DEFAULT_IPC_SOCKET_PATH;
}

export class DaemonUnavailableError extends Error {
  readonly code: string | undefined;

  constructor(socketPath: string, cause: NodeJS.ErrnoException) {
    super(`locald daemon socket ${socketPath} unavailable: ${cause.message}`);
    this.name = "DaemonUnavailableError";
    this.code = cause.code;
  }
}

export function isDaemonUnavailableError(error: unknown): boolean {
  return error instanceof DaemonUnavailableError;
}

export function sendIpcRequest<TResponse>(
  request: Record<string, unknown>,
  options: { socketPath?: string; timeoutMs?: number } = {},
): Promise<TResponse> {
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
      const payload = JSON.stringify(request);
      socket.write(payload, "utf8");
      socket.end();
    });

    socket.on("data", (chunk: Buffer) => {
      chunks.push(chunk);
    });

    socket.on("end", () => {
      const raw = Buffer.concat(chunks).toString("utf8").trim();
      if (!raw) {
        finish(() => {
          reject(new Error(`locald IPC socket ${socketPath} closed without a response`));
        });
        return;
      }
      try {
        const parsed = JSON.parse(raw) as TResponse;
        finish(() => resolve(parsed));
      } catch (error) {
        finish(() => {
          reject(
            new Error(
              `invalid locald IPC JSON response: ${error instanceof Error ? error.message : String(error)}`,
            ),
          );
        });
      }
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

export function unwrapIpcResponse<T>(
  response: unknown,
  expectedVariant: string,
): T {
  if (typeof response === "string") {
    if (response === expectedVariant) {
      return undefined as T;
    }
    throw new Error(`unexpected locald IPC response: ${response}`);
  }
  if (response && typeof response === "object") {
    const record = response as Record<string, unknown>;
    if (typeof record.Error === "string") {
      throw new Error(record.Error);
    }
    if (record.Error && typeof record.Error === "object") {
      const err = record.Error as Record<string, unknown>;
      const message =
        typeof err.message === "string"
          ? err.message
          : JSON.stringify(record.Error);
      const nextStep =
        typeof err.next_step === "string" && err.next_step.length > 0
          ? ` (${err.next_step})`
          : "";
      throw new Error(`${message}${nextStep}`);
    }
    if (expectedVariant in record) {
      return record[expectedVariant] as T;
    }
  }
  throw new Error(
    `unexpected locald IPC response; expected ${expectedVariant}`,
  );
}

declare const process: {
  env: Record<string, string | undefined>;
};

declare module "node:test" {
  export default function test(name: string, fn: () => void | Promise<void>): void;
}

declare module "node:assert/strict" {
  const assertStrict: {
    equal<T>(actual: unknown, expected: T, message?: string): void;
    deepEqual<T>(actual: unknown, expected: T, message?: string): void;
    ok(value: unknown, message?: string): asserts value;
  };
  export default assertStrict;
}

declare module "node:crypto" {
  export interface Hash {
    update(data: string): Hash;
    digest(encoding: "base64url" | "hex"): string;
  }
  export interface RandomBytesBuffer {
    toString(encoding: "base64url" | "hex"): string;
  }
  export function randomBytes(size: number): RandomBytesBuffer;
  export function createHash(algorithm: "sha256"): Hash;
  const cryptoDefault: {
    randomBytes: typeof randomBytes;
    createHash: typeof createHash;
  };
  export default cryptoDefault;
}

declare module "node:http" {
  export interface IncomingMessage {
    url?: string;
    method?: string;
    on(event: "data", listener: (chunk: string | Uint8Array) => void): IncomingMessage;
    on(event: "end", listener: () => void): IncomingMessage;
    on(event: "error", listener: (err: Error) => void): IncomingMessage;
  }
  export interface ServerResponse {
    writeHead(statusCode: number, headers?: Record<string, string>): ServerResponse;
    end(data?: string): void;
  }
  export interface AddressInfo {
    port: number;
    address: string;
    family: string;
  }
  export interface Server {
    listen(port: number, host: string, cb: () => void): Server;
    close(cb?: () => void): Server;
    address(): AddressInfo | string | null;
    once(event: "error", listener: (err: Error) => void): Server;
    off(event: "error", listener: (err: Error) => void): Server;
  }
  export function createServer(
    listener: (req: IncomingMessage, res: ServerResponse) => void,
  ): Server;
  const httpDefault: {
    createServer: typeof createServer;
  };
  export default httpDefault;
}

declare module "node:fs" {
  export function readFileSync(path: string, encoding: "utf8"): string;
  export function unlinkSync(path: string): void;
  export function existsSync(path: string): boolean;
  export function writeFileSync(path: string, data: string, options?: { encoding?: "utf8"; mode?: number }): void;
  export function mkdirSync(path: string, options?: { recursive?: boolean; mode?: number }): void;
  const fsDefault: {
    readFileSync: typeof readFileSync;
    unlinkSync: typeof unlinkSync;
    existsSync: typeof existsSync;
    writeFileSync: typeof writeFileSync;
    mkdirSync: typeof mkdirSync;
  };
  export default fsDefault;
}

declare module "node:os" {
  export function homedir(): string;
  export function platform(): string;
  export function arch(): string;
  export function tmpdir(): string;
  const osDefault: {
    homedir: typeof homedir;
    platform: typeof platform;
    arch: typeof arch;
    tmpdir: typeof tmpdir;
  };
  export default osDefault;
}

declare module "node:path" {
  export function join(...paths: string[]): string;
  const pathDefault: {
    join: typeof join;
  };
  export default pathDefault;
}

declare module "node:child_process" {
  export function execFile(
    file: string,
    args: readonly string[],
    options: { timeout?: number; windowsHide?: boolean },
    callback: (error: Error | null, stdout: string, stderr: string) => void,
  ): void;
  const cpDefault: {
    execFile: typeof execFile;
  };
  export default cpDefault;
}

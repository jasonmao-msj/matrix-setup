interface NodeBuffer extends Uint8Array {
  toString(encoding?: "utf8" | "base64" | "base64url" | "hex"): string;
}

declare const Buffer: {
  from(data: string, encoding?: "utf8" | "base64" | "base64url" | "hex"): NodeBuffer;
  from(data: Uint8Array | ArrayBuffer | readonly number[]): NodeBuffer;
  concat(list: readonly Uint8Array[], totalLength?: number): NodeBuffer;
  isBuffer(value: unknown): value is NodeBuffer;
};

declare const process: {
  env: Record<string, string | undefined>;
  pid: number;
  cwd(): string;
  execPath: string;
  kill(pid: number, signal?: number): boolean;
};

declare module "node:test" {
  export default function test(name: string, fn: () => void | Promise<void>): void;
}

declare module "node:assert/strict" {
  const assertStrict: {
    equal<T>(actual: unknown, expected: T, message?: string): void;
    notEqual<T>(actual: unknown, expected: T, message?: string): void;
    deepEqual<T>(actual: unknown, expected: T, message?: string): void;
    ok(value: unknown, message?: string): asserts value;
    match(value: string, regExp: RegExp, message?: string): void;
    rejects(fn: Promise<unknown> | (() => Promise<unknown>), error?: RegExp | ((err: unknown) => boolean), message?: string): Promise<void>;
    throws(fn: () => unknown, error?: RegExp | ((err: unknown) => boolean), message?: string): void;
  };
  export default assertStrict;
}

declare module "node:crypto" {
  export interface Hash {
    update(data: string | Uint8Array): Hash;
    digest(encoding: "base64url" | "hex"): string;
  }
  export interface KeyObject {
    readonly type: string;
  }
  export interface RandomBytesBuffer extends Uint8Array {
    toString(encoding: "base64url" | "hex"): string;
  }
  export function randomBytes(size: number): RandomBytesBuffer;
  export function createHash(algorithm: "sha256"): Hash;
  export function createPublicKey(
    key:
      | string
      | Uint8Array
      | { key: string | Uint8Array; format?: "pem" | "der"; type?: "spki" },
  ): KeyObject;
  export function createPrivateKey(
    key:
      | string
      | Uint8Array
      | { key: string | Uint8Array; format?: "pem" | "der"; type?: "pkcs8" },
  ): KeyObject;
  export function verify(
    algorithm: string | null | undefined,
    data: Uint8Array,
    key: KeyObject | string,
    signature: Uint8Array,
  ): boolean;
  export function sign(
    algorithm: string | null | undefined,
    data: Uint8Array,
    key: KeyObject | string,
  ): NodeBuffer;
  export function generateKeyPairSync(
    type: "ed25519",
    options?: {
      publicKeyEncoding?: { type: "spki"; format: "der" | "pem" };
      privateKeyEncoding?: { type: "pkcs8"; format: "der" | "pem" };
    },
  ): { publicKey: NodeBuffer | string; privateKey: NodeBuffer | string };
  const cryptoDefault: {
    randomBytes: typeof randomBytes;
    createHash: typeof createHash;
    createPublicKey: typeof createPublicKey;
    createPrivateKey: typeof createPrivateKey;
    verify: typeof verify;
    sign: typeof sign;
    generateKeyPairSync: typeof generateKeyPairSync;
  };
  export default cryptoDefault;
}

declare module "node:zlib" {
  export interface Gunzip {
    on(event: "data", listener: (chunk: Uint8Array) => void): Gunzip;
    on(event: "end", listener: () => void): Gunzip;
    on(event: "error", listener: (err: Error) => void): Gunzip;
    write(chunk: Uint8Array): boolean;
    end(): void;
    destroy(error?: Error): void;
  }
  export function createGunzip(): Gunzip;
  export function gzipSync(data: Uint8Array | string, options?: { level?: number }): NodeBuffer;
  const zlibDefault: {
    createGunzip: typeof createGunzip;
    gzipSync: typeof gzipSync;
  };
  export default zlibDefault;
}

declare module "node:dns" {
  export interface LookupAddress {
    address: string;
    family: number;
  }
  export const promises: {
    lookup(hostname: string, options: { all: true }): Promise<LookupAddress[]>;
    lookup(hostname: string): Promise<LookupAddress>;
  };
  const dnsDefault: {
    promises: typeof promises;
  };
  export default dnsDefault;
}

declare module "node:http" {
  export interface IncomingMessage {
    url?: string;
    method?: string;
    headers?: Record<string, string | string[] | undefined>;
    on(event: "data", listener: (chunk: string | Uint8Array) => void): IncomingMessage;
    on(event: "end", listener: () => void): IncomingMessage;
    on(event: "error", listener: (err: Error) => void): IncomingMessage;
  }
  export interface ServerResponse {
    writeHead(statusCode: number, headers?: Record<string, string>): ServerResponse;
    end(data?: string | Uint8Array): void;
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
  export interface Stats {
    isSymbolicLink(): boolean;
    isDirectory(): boolean;
    isFile(): boolean;
    size: number;
    mtimeMs: number;
  }
  export function readFileSync(path: string, encoding: "utf8"): string;
  export function readFileSync(path: string): NodeBuffer;
  export function unlinkSync(path: string): void;
  export function existsSync(path: string): boolean;
  export function writeFileSync(
    path: string,
    data: string | Uint8Array,
    options?: "utf8" | { encoding?: "utf8"; mode?: number; flag?: string },
  ): void;
  export function mkdirSync(path: string, options?: { recursive?: boolean; mode?: number }): void;
  export function lstatSync(path: string): Stats;
  export function statSync(path: string): Stats;
  export function realpathSync(path: string): string;
  export function renameSync(oldPath: string, newPath: string): void;
  export function rmSync(path: string, options?: { recursive?: boolean; force?: boolean }): void;
  export function readdirSync(path: string): string[];
  export function chmodSync(path: string, mode: number): void;
  export function openSync(path: string, flags: string, mode?: number): number;
  export function closeSync(fd: number): void;
  export function writeSync(fd: number, data: string | Uint8Array): number;
  export function symlinkSync(target: string, path: string): void;
  export function utimesSync(path: string, atime: number | Date, mtime: number | Date): void;
  const fsDefault: {
    readFileSync: typeof readFileSync;
    unlinkSync: typeof unlinkSync;
    existsSync: typeof existsSync;
    writeFileSync: typeof writeFileSync;
    mkdirSync: typeof mkdirSync;
    lstatSync: typeof lstatSync;
    statSync: typeof statSync;
    realpathSync: typeof realpathSync;
    renameSync: typeof renameSync;
    rmSync: typeof rmSync;
    readdirSync: typeof readdirSync;
    chmodSync: typeof chmodSync;
    openSync: typeof openSync;
    closeSync: typeof closeSync;
    writeSync: typeof writeSync;
    symlinkSync: typeof symlinkSync;
    utimesSync: typeof utimesSync;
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
  export const delimiter: string;
  export const sep: string;
  export function join(...paths: string[]): string;
  export function dirname(p: string): string;
  export function basename(p: string): string;
  export function resolve(...paths: string[]): string;
  export function normalize(p: string): string;
  const pathDefault: {
    delimiter: string;
    sep: string;
    join: typeof join;
    dirname: typeof dirname;
    basename: typeof basename;
    resolve: typeof resolve;
    normalize: typeof normalize;
  };
  export default pathDefault;
}

declare module "node:child_process" {
  export interface ChildProcess {
    readonly pid?: number;
    unref(): void;
  }
  export function execFile(
    file: string,
    args: readonly string[],
    options: { timeout?: number; windowsHide?: boolean },
    callback: (error: Error | null, stdout: string, stderr: string) => void,
  ): void;
  export function spawn(
    command: string,
    args: readonly string[],
    options?: {
      detached?: boolean;
      stdio?: "ignore" | "pipe" | "inherit";
      windowsHide?: boolean;
    },
  ): ChildProcess;
  const cpDefault: {
    execFile: typeof execFile;
    spawn: typeof spawn;
  };
  export default cpDefault;
}

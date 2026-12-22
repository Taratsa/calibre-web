declare module "bittorrent-dht" {
  export interface PutOptions {
    k: Buffer;
    seq: number;
    v: unknown;
    sign: (buf: Buffer) => Buffer;
  }
  export interface GetResult {
    v: { ih?: Buffer };
    k: Buffer;
    sig: Buffer;
    seq: number;
  }
  export interface DhtOptions {
    verify?: (sig: Buffer, buf: Buffer, k: Buffer) => boolean;
    bootstrap?: boolean | string[];
  }
  export default class DHT {
    constructor(opts?: DhtOptions);
    ready: boolean;
    destroyed: boolean;
    listen(port: number, address: string, cb?: () => void): void;
    listen(cb?: () => void): void;
    address(): { address: string; port: number };
    on(event: string, cb: (...args: any[]) => void): this;
    once(event: string, cb: (...args: any[]) => void): this;
    put(opts: PutOptions, cb: (err: Error | null, hash: Buffer, stored: number) => void): Buffer;
    get(key: Buffer, cb: (err: Error | null, res: GetResult | null) => void): void;
    destroy(cb?: () => void): void;
  }
}

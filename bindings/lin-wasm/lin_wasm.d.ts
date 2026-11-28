/**
 * TypeScript definitions for `@lin-db/wasm` linear-memory guest ABI (`LIN-1951`).
 */

export declare const LIN_WASM_OK = 0;
export declare const LIN_WASM_ERR_NULL_POINTER = -1;
export declare const LIN_WASM_ERR_INVALID_UTF8 = -2;
export declare const LIN_WASM_ERR_PARSE = -3;
export declare const LIN_WASM_ERR_CHECK = -4;
export declare const LIN_WASM_ERR_RUNTIME = -5;
export declare const LIN_WASM_ERR_INVALID_HANDLE = -6;
export declare const LIN_WASM_ERR_PANIC = -99;

export interface LinWasmEvalEnvelope<TRow = Record<string, unknown>> {
  ok: boolean;
  gen: number;
  affected: number;
  rows: TRow[];
  explain?: string | null;
}

/**
 * Raw WebAssembly exports exposed by `lin_wasm.wasm`.
 *
 * Pointer and byte-length parameters are byte offsets/lengths inside `memory`.
 * Output buffers written to `outPtrAddr` / `outLenAddr` must be released via
 * `lin_wasm_dealloc(ptr, len)`.
 */
export interface LinWasmExports extends WebAssembly.Exports {
  readonly memory: WebAssembly.Memory;

  lin_wasm_alloc(len: number): number;
  lin_wasm_dealloc(ptr: number, len: number): void;

  lin_wasm_db_create(): number;
  lin_wasm_db_drop(dbHandle: number): number;

  lin_wasm_eval_json(
    dbHandle: number,
    queryPtr: number,
    queryLen: number,
    outPtrAddr: number,
    outLenAddr: number
  ): number;

  lin_wasm_format_query(
    queryPtr: number,
    queryLen: number,
    outPtrAddr: number,
    outLenAddr: number
  ): number;

  lin_wasm_last_error(outPtrAddr: number, outLenAddr: number): number;
}

export interface LinWasmInstance {
  exports: LinWasmExports;
}

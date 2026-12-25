import { readFileSync } from "node:fs";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const file = fileURLToPath(new URL("../../crates/eggdb-bench/src/wasm_kernels.wasm", import.meta.url));
const kernels = [["fibonacci", 20], ["primes", 20000], ["wave", 20000]];
const samples = 15;
const sampleMs = 40;

function median(values) {
  const sorted = [...values].sort((left, right) => left - right);
  return sorted[Math.floor(sorted.length / 2)];
}

function nanosecondsPerCall(call) {
  let calls = 1;
  while (true) {
    const start = process.hrtime.bigint();
    for (let at = 0; at < calls; at += 1) call();
    if (Number(process.hrtime.bigint() - start) >= sampleMs * 1e6) break;
    calls *= 2;
  }
  const measured = [];
  for (let sample = 0; sample < samples; sample += 1) {
    const start = process.hrtime.bigint();
    for (let at = 0; at < calls; at += 1) call();
    measured.push(Number(process.hrtime.bigint() - start) / calls);
  }
  return median(measured);
}

const module = new WebAssembly.Module(readFileSync(file));
const exported = new WebAssembly.Instance(module).exports;
for (const [name, argument] of kernels) {
  const nanoseconds = nanosecondsPerCall(() => exported[name](argument));
  console.log(`node-${process.versions.node} wasm.${name} ns_per_call ${nanoseconds.toFixed(0)}`);
}

const wasmtime = spawnSync("wasmtime", ["--version"], { encoding: "utf8" });
if (wasmtime.status === 0) {
  const version = wasmtime.stdout.trim().replaceAll(" ", "-");
  const seconds = (name, argument) => {
    const start = process.hrtime.bigint();
    const ran = spawnSync("wasmtime", ["run", "--invoke", name, file, String(argument)]);
    if (ran.status !== 0) throw new Error(`wasmtime could not run ${name}`);
    return Number(process.hrtime.bigint() - start);
  };
  const long = { fibonacci: 35, primes: 1000000, wave: 200000000 };
  for (const [name] of kernels) {
    const starting = median(Array.from({ length: 5 }, () => seconds(name, 2)));
    const running = median(Array.from({ length: 5 }, () => seconds(name, long[name])));
    console.log(`${version} wasm.${name} ns_for_${long[name]} ${(running - starting).toFixed(0)}`);
  }
}

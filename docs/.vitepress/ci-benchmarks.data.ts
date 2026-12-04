import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { loadBenchmark } from "./benchmark-loader";
import type { BenchmarkResults } from "./benchmarks.data";

const benchmarks = resolve(
  dirname(fileURLToPath(import.meta.url)),
  "../../benchmarks",
);
const path = (subject: string) =>
  resolve(benchmarks, `results-ci-${subject}.json`);

// One file per project, each from its own run of the bench-ci-caches
// workflow. A project that has not been measured loads as null.
const SUBJECTS = ["hk", "aube", "mise"] as const;

declare const data: Record<(typeof SUBJECTS)[number], BenchmarkResults | null>;
export { data };

export default {
  watch: SUBJECTS.map(path),
  load: () =>
    Object.fromEntries(
      SUBJECTS.map((subject) => [subject, loadBenchmark(path(subject), subject)]),
    ),
};

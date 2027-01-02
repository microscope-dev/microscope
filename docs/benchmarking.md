# Benchmarking

`microscope bench` compares two or more builds using paired unprofiled executions in balanced `AB`/`BA` order, then reports a 95% confidence interval and a verdict (`Faster`, `Slower`, or `Practically equivalent`).

## Basic comparison

Pass the baseline first and one or more candidates after it, followed by shared arguments after `--`:

```sh
microscope bench ./build-old ./build-new -- --input data.bin
```

Give targets readable names, pin CPUs, and set warmup and repeat counts:

```sh
microscope bench -n baseline -n simd --cpu 2 -w 5 -r 40 ./build-old ./build-new -- data.bin
```

Compare three or more targets against an explicit baseline:

```sh
microscope bench --base ./scalar -n scalar -n avx2 -n avx512 ./avx2 ./avx512 -- data.bin
```

## Explaining speedups with profiles

Add `--profile` to record separate follow-up CPU profiles after timing finishes (profiled runs never enter the timing samples). Add `--tree` or `--disassemble` to print a call-tree or instruction-level diff right in the report:

```sh
microscope bench --profile ./build-old ./build-new -- data.bin
microscope bench --tree ./build-old ./build-new -- data.bin
microscope bench --disassemble ./build-old ./build-new -- data.bin
```

Save the `.usprof` files into a directory with `--profile=./bench-profiles`, or open the results in the browser with `--web`.

## Parameter sweeps and validation

Sweep parameters across builds with `--param` (substitutes `{NAME}` in targets, args, env, and `--input`):

```sh
microscope bench --param size=1000,10000,100000 ./build-old ./build-new -- --n {size}
```

Verify that both builds produce identical stdout on every pair with `--check-output`, or run a custom validator script with `--validator`:

```sh
microscope bench --check-output ./build-old ./build-new -- data.bin
```

Use `--setup`, `--prepare`, and `--cleanup` for hooks outside the wall-clock timer, and `--baseline-env` / `--candidate-env` to compare the same binary under different environment variables:

```sh
microscope bench -n default -n tuned --candidate-env WORKERS=8 ./app ./app -- data.bin
```

## Saving and re-evaluating results

Save the full JSON report and export a Markdown summary table (for example, for a pull request):

```sh
microscope bench -o results.json --export-markdown summary.md ./build-old ./build-new -- data.bin
```

Re-render a saved report or test a different practical equivalence threshold without re-running the benchmark:

```sh
microscope bench show results.json
microscope bench show results.json --threshold 5.0
```

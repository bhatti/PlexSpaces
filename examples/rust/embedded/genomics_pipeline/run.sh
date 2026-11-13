# run.sh - run the standalone pipeline on the bundled sample (no build step, no arguments).
# Usage:   ./run.sh          (from this directory)
# Example: ./run.sh
# scripts/run.sh does the same and also builds first and accepts SAMPLE_ID and FASTQ_PATH.
cargo run -- --sample-id SAMPLE001 --fastq test_data/sample001.fastq

#!/bin/sh
set -eu

directory=${MUNI_BROWSER_OCR_DIR:-target/ui/ocr}
mkdir -p "$directory"
temporary=$(mktemp -d "$directory/.models.XXXXXXXX")
trap 'rm -f "$temporary/inference.onnx" "$temporary/inference.yml" "$temporary/model.tar"; rmdir "$temporary"' EXIT
trap 'exit 1' HUP INT TERM

digest() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum | cut -d ' ' -f 1
    else
        shasum -a 256 | cut -d ' ' -f 1
    fi
}

install_model() {
    role=$1
    revision=$2
    weights=$3
    config=$4
    archive="$directory/medium-$role.tar"
    if [ -f "$archive" ] &&
        [ "$(tar -xOf "$archive" inference.onnx | digest)" = "$weights" ] &&
        [ "$(tar -xOf "$archive" inference.yml | digest)" = "$config" ]; then
        return
    fi
    base="https://huggingface.co/PaddlePaddle/PP-OCRv6_medium_${role}_onnx/resolve/$revision"
    curl --fail --silent --show-error --location --retry 2 --output "$temporary/inference.onnx" "$base/inference.onnx?download=true"
    curl --fail --silent --show-error --location --retry 2 --output "$temporary/inference.yml" "$base/inference.yml"
    if [ "$(digest < "$temporary/inference.onnx")" != "$weights" ] ||
        [ "$(digest < "$temporary/inference.yml")" != "$config" ]; then
        printf 'PP-OCRv6 Medium %s checksum verification failed\n' "$role" >&2
        exit 1
    fi
    tar -cf "$temporary/model.tar" -C "$temporary" inference.onnx inference.yml
    mv -f "$temporary/model.tar" "$archive"
}

install_model det 61323801669c338b7891481ec7bac61ce31b576a \
    eb13b44b25bb36f89528b68720af8a61d9cf381176107f465db1757b65d086e1 \
    7298d5ead546584af2504d03355f881ac7a7bc0eb1e282d3e159277c1d0af871
install_model rec 50c7eacafc52fa7bcf4194e8cd08e46f8558504b \
    9c09abf0957f7968c7586464b7397b84ad2387a0497a351af40e9acc71b673ba \
    991b700facf5b50a7de193468207d5f4255b538dde0d312ae3b7c7a9b6873129
printf 'PP-OCRv6 Medium is ready in %s\n' "$directory"

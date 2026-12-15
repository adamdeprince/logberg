import { copyFile, mkdir, readdir } from "node:fs/promises";
import { build } from "esbuild";

const output = "target/ui/ocr";
await mkdir(output, { recursive: true });
await build({
  entryPoints: ["assets/ocr.src.js"],
  bundle: true,
  format: "esm",
  outfile: `${output}/browser.js`,
  plugins: [{
    name: "opencv-runtime-in-worker",
    setup(build) {
      // The packaged PaddleOCR worker includes OpenCV. The page uses its transport client.
      build.onResolve({ filter: /^@techstark\/opencv-js$/ }, () => ({ path: "opencv", namespace: "worker-runtime" }));
      build.onLoad({ filter: /^opencv$/, namespace: "worker-runtime" }, () => ({ contents: "export default null;" }));
    },
  }],
});
const paddleAssets = "node_modules/@paddleocr/paddleocr-js/dist/assets";
const workers = (await readdir(paddleAssets)).filter(name => /^worker-entry-.*\.js$/.test(name));
if (workers.length !== 1) throw new Error("Expected one packaged PaddleOCR worker");
await copyFile(`${paddleAssets}/${workers[0]}`, `${output}/recognize.js`);
await copyFile("node_modules/pdfjs-dist/build/pdf.worker.mjs", `${output}/pdf.worker.mjs`);
for (const [directory, pattern] of [
  ["node_modules/onnxruntime-web/dist", /^ort-wasm-.*\.(?:mjs|wasm)$/],
  ["node_modules/pdfjs-dist/wasm", /\.(?:js|wasm)$/],
  ["node_modules/pdfjs-dist/standard_fonts", /\.(?:pfb|ttf)$/],
  ["node_modules/pdfjs-dist/cmaps", /\.bcmap$/],
]) {
  await Promise.all((await readdir(directory)).filter(name => pattern.test(name)).map(name => copyFile(`${directory}/${name}`, `${output}/${name}`)));
}

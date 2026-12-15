import { PaddleOCR } from "@paddleocr/paddleocr-js";
import { getDocument, GlobalWorkerOptions } from "pdfjs-dist";

const root = new URL("./", import.meta.url).href;
GlobalWorkerOptions.workerSrc = root + "pdf.worker.mjs";
let engine;

async function readText(image) {
  if (!engine) {
    let worker;
    engine = PaddleOCR.create({
      textDetectionModelName: "PP-OCRv6_medium_det",
      textRecognitionModelName: "PP-OCRv6_medium_rec",
      textDetectionModelAsset: { url: root + "medium-det.tar" },
      textRecognitionModelAsset: { url: root + "medium-rec.tar" },
      ortOptions: { backend: "auto", wasmPaths: root, numThreads: 1, proxy: false },
      worker: { createWorker: () => worker = new Worker(root + "recognize.js", { type: "module" }) },
    }).catch(error => {
      worker?.terminate();
      engine = undefined;
      throw error;
    });
  }
  const ocr = await engine;
  const results = await ocr.predict(image);
  return results.flatMap(page => page.items.map(item => item.text)).join("\n");
}

export async function transcribe(blob, progress = () => {}, signal) {
  const signature = new TextDecoder().decode(await blob.slice(0, 5).arrayBuffer());
  signal?.throwIfAborted();
  if (blob.type !== "application/pdf" && signature !== "%PDF-") {
    progress(0, 1);
    return readText(blob);
  }
  const task = getDocument({ data: await blob.arrayBuffer(), wasmUrl: root, standardFontDataUrl: root, cMapUrl: root, cMapPacked: true, isEvalSupported: false });
  try {
    const pdf = await task.promise;
    const parts = [];
    const canvas = document.createElement("canvas");
    for (let number = 1; number <= pdf.numPages; number++) {
      signal?.throwIfAborted();
      progress(number - 1, pdf.numPages);
      const page = await pdf.getPage(number);
      // PDF points are 1/72 inch. Render at 180 dpi for text-line recognition.
      const viewport = page.getViewport({ scale: 180 / 72 });
      canvas.width = Math.ceil(viewport.width);
      canvas.height = Math.ceil(viewport.height);
      await page.render({ canvas, canvasContext: canvas.getContext("2d"), viewport }).promise;
      signal?.throwIfAborted();
      parts.push(await readText(canvas));
      page.cleanup();
    }
    return parts.join("\n\n");
  } finally {
    await task.destroy();
  }
}

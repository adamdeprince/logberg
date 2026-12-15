"""Serve one loaded PaddleOCR-VL-1.8 pipeline using JSON lines on stdio."""

import json
import os
import sys

# Keep native Paddle and dependency logs out of the JSON protocol.
reply = os.fdopen(os.dup(sys.stdout.fileno()), "w", encoding="utf-8", buffering=1)
os.dup2(sys.stderr.fileno(), sys.stdout.fileno())

from paddleocr import PaddleOCRVL

options = {"pipeline_version": "v1.8", "cpu_threads": 1, "use_queues": False}
if os.environ.get("MUNI_PADDLE_OCR_DEVICE"):
    options["device"] = os.environ["MUNI_PADDLE_OCR_DEVICE"]
pipeline = PaddleOCRVL(**options)

for line in sys.stdin:
    try:
        path = json.loads(line)["path"]
        pages = [page.markdown["markdown_texts"] for page in pipeline.predict(path)]
        print(json.dumps({"text": "\n\n".join(pages)}, ensure_ascii=False), file=reply)
    except Exception as error:
        print(json.dumps({"error": str(error)}), file=reply)

import assert from "node:assert/strict";
import { test } from "node:test";
import { sentence } from "./format.ts";

test("a message ends with a full stop unless it already ends a sentence", () => {
  assert.equal(
    sentence("No camera available on this device (e.g., iOS Simulator)"),
    "No camera available on this device (e.g., iOS Simulator).",
  );
  assert.equal(sentence("Camera access was denied. "), "Camera access was denied.");
  assert.equal(sentence("Is the camera busy?"), "Is the camera busy?");
});

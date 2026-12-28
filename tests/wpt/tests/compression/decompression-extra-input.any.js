// META: global=window,worker
// META: script=resources/decompression-input.js

'use strict';

const tests = compressedBytes.map(
  ([format, chunk]) => [format, new Uint8Array([...chunk, 0])]
);

for (const [format, chunk] of tests) {
  promise_test(async t => {
    const ds = new DecompressionStream(format);
    const reader = ds.readable.getReader();
    const writer = ds.writable.getWriter();
    writer.write(chunk).catch(() => { });
    const { done, value } = await reader.read();
    assert_array_equals(Array.from(value), expectedChunkValue, "value should match");
    await promise_rejects_js(t, TypeError, reader.read(), "Extra input should eventually throw");
  }, `decompressing ${format} input with extra pad should still give the output`);
}

function decompressChunks(format, chunks) {
  const input = new ReadableStream({
    start(controller) {
      for (const chunk of chunks) {
        controller.enqueue(chunk);
      }
      controller.close();
    }
  });
  return input.pipeThrough(new DecompressionStream(format));
}

for (const [format, chunk] of compressedBytes) {
  promise_test(async t => {
    const decoded = decompressChunks(format, [chunk, new Uint8Array([0])]);
    await promise_rejects_js(t, TypeError, new Response(decoded).arrayBuffer(),
                             "The later nonempty chunk should throw");
  }, `decompressing ${format} rejects extra input in a separate chunk`);

  promise_test(async () => {
    const decoded = decompressChunks(format, [chunk, new Uint8Array(0)]);
    const bytes = new Uint8Array(await new Response(decoded).arrayBuffer());
    assert_array_equals(bytes, expectedChunkValue, "An empty trailing chunk should not change the result");
  }, `decompressing ${format} accepts an empty chunk after complete input`);
}

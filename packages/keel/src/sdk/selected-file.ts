import { createUtf8Decoder, decodeBase64 } from '../guest/runtime/reconciler/sandbox-compat';
import type { FileImageSource } from '../shared/style-types';

export type SelectedFileMetadata = { fileId: string; name: string; size: number; type: string };
export type SelectedFileAccess = {
  /** Fetch one bounded chunk starting at the given byte offset. */
  read(input: { fileId: string; offset: number }): Promise<string>;
  release(input: { fileId: string; reference: true }): Promise<void>;
};

export type FilePickerOptions = {
  source?: 'files' | 'photos';
  accept?: string[];
  multiple?: boolean;
};

export function createFilePicker(
  pick: (
    options: FilePickerOptions & { reference: true }
  ) => Promise<{ files: SelectedFileMetadata[] }>,
  access: SelectedFileAccess
) {
  return async (options: FilePickerOptions = {}): Promise<{ files: File[] }> => {
    const { files } = await pick({ ...options, reference: true });
    return { files: files.map((metadata) => new File(metadata, access)) };
  };
}

/** A picker result backed by the platform Host for the lifetime of the document. */
export class File {
  /** Maximum file size that arrayBuffer() or text() can materialize. */
  static readonly maxBufferBytes = 32 * 1024 * 1024;

  readonly fileId: string;
  readonly name: string;
  readonly size: number;
  readonly type: string;
  readonly #access: SelectedFileAccess;

  constructor(metadata: SelectedFileMetadata, access: SelectedFileAccess) {
    this.fileId = metadata.fileId;
    this.name = metadata.name;
    this.size = metadata.size;
    this.type = metadata.type;
    this.#access = access;
    Object.freeze(this);
  }

  get imageSource(): FileImageSource {
    return { fileId: this.fileId, variant: 'image' };
  }
  get thumbnailSource(): FileImageSource {
    return { fileId: this.fileId, variant: 'thumbnail' };
  }

  /** Issue one Host read per chunk, when the consumer advances the iterator. */
  async *stream(): AsyncGenerator<Uint8Array, void> {
    for (let offset = 0; offset < this.size; ) {
      const chunk = decodeBase64(await this.#access.read({ fileId: this.fileId, offset }));
      if (chunk.byteLength === 0 || chunk.byteLength > this.size - offset) {
        throw new Error('The selected file changed during the read.');
      }
      offset += chunk.byteLength;
      yield chunk;
    }
  }

  /** Combine successive stream reads into one buffer, up to File.maxBufferBytes. */
  async arrayBuffer(): Promise<ArrayBuffer> {
    if (this.size > File.maxBufferBytes)
      throw new RangeError('Use file.stream() for reads over 32 MiB.');
    const data = new Uint8Array(this.size);
    let offset = 0;
    for await (const chunk of this.stream()) {
      data.set(chunk, offset);
      offset += chunk.byteLength;
    }
    return data.buffer;
  }

  /** Decode a complete UTF-8 buffer with the same size limit as arrayBuffer(). */
  async text(): Promise<string> {
    return createUtf8Decoder()(new Uint8Array(await this.arrayBuffer()));
  }

  async release(): Promise<void> {
    await this.#access.release({ fileId: this.fileId, reference: true });
  }
}

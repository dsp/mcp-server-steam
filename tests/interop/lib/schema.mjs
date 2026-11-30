// JSON Schema checks with Ajv in strict mode, independent of the validator
// bundled in the SDK: what a host with its own, stricter validator would
// make of the server's schemas.
//
// MCP schemas without `$schema` are JSON Schema 2020-12.
import Ajv2020 from 'ajv/dist/2020.js';

/**
 * A strict Ajv that collects whatever it would have logged. `strict: true`
 * turns every strict-mode restriction into an error: unknown keywords and
 * formats, ignored keywords, ambiguous types, tuples without bounds,
 * required properties that are not defined.
 */
function strictAjv() {
  const messages = [];
  const collect = (level) => (...parts) => messages.push(`${level}: ${parts.join(' ')}`);
  const ajv = new Ajv2020({
    strict: true,
    allErrors: true,
    logger: { log: collect('log'), warn: collect('warn'), error: collect('error') },
  });
  return { ajv, messages };
}

/**
 * Compiles `schema` strictly. Returns the validator, or throws with the
 * reason and everything Ajv had to say.
 */
export function compileStrict(schema, label) {
  const { ajv, messages } = strictAjv();
  let validate;
  try {
    validate = ajv.compile(schema);
  } catch (error) {
    throw new Error(`${label} does not compile under Ajv strict mode: ${error.message}`, { cause: error });
  }
  if (messages.length > 0) {
    throw new Error(`${label} compiles under Ajv strict mode only with warnings:\n${messages.join('\n')}`);
  }
  return validate;
}

/** Throws unless `value` is valid under the compiled `validate`. */
export function assertValid(validate, value, label) {
  if (!validate(value)) {
    const problems = validate.errors.map((error) => `  ${error.instancePath || '/'} ${error.message} ${JSON.stringify(error.params)}`);
    throw new Error(`${label} does not match its schema:\n${problems.join('\n')}\n${JSON.stringify(value, null, 2)}`);
  }
}

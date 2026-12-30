// Records every input that the specs of Bruno's own parser (packages/bruno-lang
// in https://github.com/usebruno/bruno) parse, with the result they check, to
// cases.json. Run `pnpm install` in bruno-lang, then:
//
//   node record.js path/to/bruno/packages/bruno-lang
const fs = require('fs');
const path = require('path');
const Module = require('module');
const assert = require('assert');

const lang = path.resolve(process.argv[2]);
const kinds = {
  [path.join(lang, 'v2/src/bruToJson.js')]: 'request',
  [path.join(lang, 'v2/src/collectionBruToJson.js')]: 'collection',
  [path.join(lang, 'v2/src/envToJson.js')]: 'environment'
};
const cases = new Map();
const titles = [];

const load = Module._load;
Module._load = function (request, parent, ...rest) {
  const parser = load.call(this, request, parent, ...rest);
  const file = request.startsWith('.') ? Module._resolveFilename(request, parent) : request;
  const kind = kinds[file];
  if (!kind || !parent.filename.endsWith('.spec.js')) return parser;
  return (input) => {
    const entry = { name: titles.join(' > '), kind, input };
    try {
      const output = JSON.parse(JSON.stringify(parser(input)));
      // Broquest does not read examples, so only their number is checked.
      if (output.examples) output.examples = output.examples.length;
      entry.output = output;
      cases.set(kind + input, entry);
      return parser(input);
    } catch (error) {
      cases.set(kind + input, entry);
      throw error;
    }
  };
};

let failed = 0;
global.describe = (title, run) => {
  titles.push(title);
  run();
  titles.pop();
};
global.it = global.test = (title, run) => {
  titles.push(title);
  try {
    run();
  } catch (error) {
    failed++;
    console.error(`${titles.join(' > ')}: ${error.message.split('\n')[0]}`);
  }
  titles.pop();
};
global.beforeEach = () => {};
const plain = (value) => JSON.parse(JSON.stringify(value ?? null));
global.expect = (actual) => ({
  toEqual: (expected) => assert.deepStrictEqual(plain(actual), plain(expected)),
  toBe: (expected) => assert.strictEqual(actual, expected),
  toThrow: () => assert.throws(actual),
  toBeDefined: () => assert.notStrictEqual(actual, undefined),
  toBeUndefined: () => assert.strictEqual(actual, undefined),
  toContain: (expected) => assert(actual.includes(expected)),
  toHaveLength: (expected) => assert.strictEqual(actual.length, expected),
  toHaveProperty: (key) => assert(key in actual)
});
console.error = ((log) => (message) => typeof message === 'string' && log(message))(console.error);

const specs = (dir) =>
  fs.readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
    const file = path.join(dir, entry.name);
    return entry.isDirectory() ? specs(file) : file.endsWith('.spec.js') ? [file] : [];
  });
for (const file of specs(path.join(lang, 'v2/tests')).sort()) {
  titles.push(path.basename(file, '.spec.js'));
  require(file);
  titles.pop();
}

fs.writeFileSync(path.join(__dirname, 'cases.json'), JSON.stringify([...cases.values()], null, 1) + '\n');
console.log(`${cases.size} cases recorded, ${failed} specs failed`);

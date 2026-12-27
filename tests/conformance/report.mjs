// Compara o resultado da suíte de conformidade com exceptions.json e mostra um
// resumo por execução, com detalhes só das falhas.
//
// Uso: node report.mjs <pasta de resultados> <versão do MCP>/<modo>...
//
// A suíte tem um recurso parecido, `--expected-failures`, que não serve aqui:
// não guarda motivos, trata um cenário isento e pulado como exceção vencida e
// aprova um cenário obrigatório em que tudo foi pulado.

import { existsSync, readFileSync, readdirSync } from 'node:fs';
import { join } from 'node:path';

const MESSAGE_MAX = 200;
const CHECKS_SHOWN = 5;

const [output, ...runs] = process.argv.slice(2);
const read = (...path) => readFileSync(join(output, ...path), 'utf8');

/** Nome de cada modo no resumo; `url` é o de um servidor que já estava no ar. */
const MODES = { single: 'único ', multi: 'vários', url: '--url ' };

// --- Exceções ----------------------------------------------------------------

const known = new Set(
  [...read('scenarios.txt').matchAll(/^ {2}- (\S+)/gm)].map((match) => match[1])
);
const exceptions = new Map(); // cenário -> null (inteiro) ou conjunto de verificações
const invalid = [];
for (const group of JSON.parse(readFileSync(new URL('exceptions.json', import.meta.url), 'utf8'))) {
  if (!group.reason) invalid.push(`exceção sem motivo: ${JSON.stringify(group)}`);
  for (const scenario of group.scenarios ?? [group.scenario]) {
    if (!known.has(scenario)) invalid.push(`cenário inexistente na suíte: ${scenario}`);
    if (exceptions.has(scenario)) invalid.push(`cenário repetido: ${scenario}`);
    exceptions.set(scenario, group.checks ? new Set(group.checks) : null);
  }
}

// --- Avaliação ---------------------------------------------------------------

const SEVERITY = { FAILURE: 3, WARNING: 2, SUCCESS: 1 };
const failed = (check) => check.status === 'FAILURE' || check.status === 'WARNING';
// A suíte acrescenta a todo cenário a validação do formato das mensagens, que
// passa mesmo quando o cenário não verificou nada.
const proves = (check) => check.status === 'SUCCESS' && !check.id.startsWith('wire-schema-');

/** Um resultado por verificação: o mais grave, quando ela se repete. */
function collapse(checks) {
  const worst = new Map();
  for (const check of checks) {
    const current = worst.get(check.id);
    if (!current || (SEVERITY[check.status] ?? 0) > (SEVERITY[current.status] ?? 0)) {
      worst.set(check.id, check);
    }
  }
  return [...worst.values()];
}

/** Lê os cenários executados; `null` marca o que a suíte não concluiu. */
function results(run) {
  const log = read(run, 'suite.log');
  const scenarios = new Map(
    [...log.matchAll(/^=== Running scenario: (.+) ===$/gm)].map((match) => [match[1], null])
  );
  if (scenarios.size === 0 || !log.includes('=== SUMMARY ===')) return undefined;
  const folder = join(output, run, 'checks');
  for (const name of existsSync(folder) ? readdirSync(folder) : []) {
    const scenario = name.replace(/^server-/, '').replace(/-\d{4}-\d\d-\d\dT[\d-]+Z$/, '');
    const file = join(folder, name, 'checks.json');
    if (existsSync(file)) scenarios.set(scenario, collapse(JSON.parse(readFileSync(file, 'utf8'))));
  }
  return scenarios;
}

/** Devolve os problemas de um cenário; lista vazia significa aprovado. */
function evaluate(scenario, checks) {
  const excused = exceptions.get(scenario);
  if (excused === null) {
    return checks && !checks.some(failed) && checks.some(proves)
      ? ['exceção vencida: o cenário passou; retire-o de exceptions.json']
      : [];
  }
  if (!checks) return ['a suíte não concluiu o cenário; veja suite.log'];
  const problems = [];
  for (const id of excused ?? []) {
    const check = checks.find((candidate) => candidate.id === id);
    if (!check) problems.push(`exceção sem efeito: a verificação ${id} não existe`);
    else if (check.status === 'SUCCESS') problems.push(`exceção vencida: ${id} passou`);
  }
  for (const check of checks) {
    if (!failed(check) || excused?.has(check.id)) continue;
    const kind = check.status === 'WARNING' ? ' (recomendação)' : '';
    problems.push(`${check.id}${kind}: ${check.errorMessage ?? check.description}`);
  }
  if (problems.length === 0 && !checks.some(proves)) {
    problems.push('nada foi verificado: a suíte pulou o cenário inteiro');
  }
  return problems;
}

const short = (text) => {
  const line = text.replace(/\s+/g, ' ').trim();
  return line.length > MESSAGE_MAX ? `${line.slice(0, MESSAGE_MAX)}...` : line;
};

let approved = invalid.length === 0;
for (const problem of invalid) console.log(`exceptions.json: ${problem}`);

for (const run of runs) {
  const [version, mode] = run.split('/');
  const title = `${version}  ${MODES[mode]}`;
  if (existsSync(join(output, run, 'error.log'))) {
    const error = read(run, 'error.log').trim();
    approved = false;
    console.log(`${title}  REPROVADA  a execução falhou:\n${error.replace(/^/gm, '    ')}`);
    continue;
  }
  const scenarios = results(run);
  if (!scenarios) {
    approved = false;
    console.log(`${title}  REPROVADA  a suíte não terminou; veja ${join(output, run, 'suite.log')}`);
    continue;
  }
  const details = [];
  const count = { passed: 0, failed: 0, excused: 0 };
  let skipped = 0;
  for (const [scenario, checks] of scenarios) {
    const problems = evaluate(scenario, checks);
    if (problems.length > 0) {
      count.failed++;
      details.push(`  ${scenario}`);
      for (const problem of problems.slice(0, CHECKS_SHOWN)) details.push(`    - ${short(problem)}`);
      const hidden = problems.length - CHECKS_SHOWN;
      if (hidden > 0) details.push(`    - e mais ${hidden}`);
    } else if (exceptions.get(scenario) === null) {
      count.excused++;
    } else {
      count.passed++;
      skipped += checks.filter((check) => check.status === 'SKIPPED').length;
    }
  }
  approved &&= count.failed === 0;
  console.log(
    `${title}  ${count.failed === 0 ? 'aprovada ' : 'REPROVADA'}  ` +
      `${count.passed} cenários aprovados, ${count.failed} reprovados, ${count.excused} isentos` +
      (skipped > 0 ? `; ${skipped} verificações puladas nos aprovados` : '')
  );
  if (details.length > 0) console.log(details.join('\n'));
}

if (!approved) console.log(`Detalhes em ${output}/<versão>/<modo>/`);
process.exit(approved ? 0 : 1);

import { basename } from 'node:path';

export default class RequiredModulesReporter {
  onBegin(_config, suite) {
    this.tests = suite.allTests();
  }

  onEnd() {
    const errors = [];
    const aero = this.tests.filter(test => basename(test.location.file) === 'aero-panel.spec.mjs');
    if (aero.length < 12) errors.push(`Discovered ${aero.length} Aero tests, expected at least 12`);
    const completed = test => test.results.at(-1)?.status === 'passed';
    for (const test of aero) {
      const title = test.titlePath().slice(1).join(' › ');
      const result = test.results.at(-1);
      const worker = result?.attachments.find(({name}) => name === 'aero-worker');
      if (completed(test) && worker?.body) {
        console.log(`Aero passed ${title} ${worker.body.toString()}`);
      } else {
        errors.push(`Aero test ${result?.status ?? 'not run'} or missing worker evidence: ${title}`);
      }
    }
    for (const scenario of [
      'Decision 面板保存所选服务和模型后真实请求切换上游',
      'Team 加入、管理员审核入口与成员同步获批共享订阅',
      'Gateway creates, rotates and revokes working device keys',
      'Aggregate creates, edits and deletes a group using its source order',
    ]) {
      const title = `U06 ${scenario}`;
      const test = this.tests.find(test => basename(test.location.file) === 'modules.spec.mjs' && test.title === title);
      if (test && completed(test)) console.log(`U06 passed ${title}`);
      else errors.push(`Missing execution: ${title}`);
    }
    if (errors.length) {
      for (const error of errors) console.error(`Required browser coverage: ${error}`);
      return {status:'failed'};
    }
  }
}

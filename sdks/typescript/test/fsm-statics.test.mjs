// SPDX-License-Identifier: AGPL-3.0-or-later

import './support/register-wit-stubs.mjs';
import { describe, it } from 'node:test';
import assert from 'node:assert/strict';
import {
  actor, applyStaticFsm, event_actor, fsm_actor, getActorDefinition, handler, workflow_actor,
} from '../dist/decorators.js';

const { PlexSpacesActor } = await import('../dist/actor.js');

describe('class-based FSM statics', () => {
  it('PlexSpacesActor construction applies the statics', () => {
    class Order extends PlexSpacesActor {
      static FSM_STATES = ['idle', 'done'];
      static FSM_INITIAL = 'idle';
      getDefaultState() { return {}; }
    }
    assert.equal(getActorDefinition(Order), undefined);
    const instance = new Order();
    const def = getActorDefinition(instance);
    assert.equal(def.behaviorType, 'GenStateMachine');
    assert.deepEqual(def.fsmStates, ['idle', 'done']);
    assert.equal(def.fsmInitial, 'idle');
    assert.notEqual(def.fsmStates, Order.FSM_STATES);
  });

  it('applies statics once per class, not per construction', () => {
    class Once extends PlexSpacesActor {
      static FSM_STATES = ['a'];
      static FSM_INITIAL = 'a';
      getDefaultState() { return {}; }
    }
    new Once();
    const def = getActorDefinition(Once);
    Once.FSM_STATES = ['changed'];
    new Once();
    assert.equal(getActorDefinition(Once), def);
    assert.deepEqual(def.fsmStates, ['a']);
  });

  it('matches the decorator form', () => {
    class A {
      static FSM_STATES = ['a', 'b'];
      static FSM_INITIAL = 'a';
    }
    class B {}
    fsm_actor({ states: ['a', 'b'], initial: 'a' })(B);
    applyStaticFsm(A);
    assert.deepEqual(getActorDefinition(A), getActorDefinition(B));
  });

  it('leaves a class without statics untouched', () => {
    class Plain extends PlexSpacesActor {
      getDefaultState() { return {}; }
    }
    new Plain();
    assert.equal(getActorDefinition(Plain), undefined);
  });

  it('decorator values win over statics', () => {
    class D {
      static FSM_STATES = ['x'];
      static FSM_INITIAL = 'x';
    }
    fsm_actor({ states: ['p', 'q'], initial: 'p' })(D);
    applyStaticFsm(D);
    const def = getActorDefinition(D);
    assert.deepEqual(def.fsmStates, ['p', 'q']);
    assert.equal(def.fsmInitial, 'p');
  });

  for (const [name, decorate] of [
    ['@actor', actor()],
    ['@event_actor', event_actor()],
    ['@workflow_actor', workflow_actor()],
  ]) {
    it(`throws instead of flipping a class decorated with ${name}`, () => {
      class Conflict {
        static FSM_STATES = ['a'];
      }
      decorate(Conflict);
      assert.throws(() => applyStaticFsm(Conflict), /Conflict.*use @fsm_actor or drop/);
      assert.notEqual(getActorDefinition(Conflict).behaviorType, 'GenStateMachine');
    });
  }

  it('flips an undecorated class that only has handler decorators', () => {
    class H {
      static FSM_STATES = ['a'];
    }
    handler('go')(H.prototype, 'onGo', {});
    applyStaticFsm(H);
    assert.equal(getActorDefinition(H).behaviorType, 'GenStateMachine');
    assert.ok(getActorDefinition(H).handlers.go);
  });
});

describe('metadata inheritance', () => {
  it('a subclass never mutates its parent metadata', () => {
    class Parent {}
    actor({ facets: ['timer'] })(Parent);
    handler('ping')(Parent.prototype, 'onPing', {});
    const parentDef = getActorDefinition(Parent);

    class Child extends Parent {}
    assert.equal(getActorDefinition(Child), parentDef);
    fsm_actor({ states: ['s'], initial: 's' })(Child);
    handler('pong')(Child.prototype, 'onPong', {});

    const childDef = getActorDefinition(Child);
    assert.notEqual(childDef, parentDef);
    assert.equal(getActorDefinition(Parent), parentDef);
    assert.equal(parentDef.behaviorType, 'GenServer');
    assert.equal(parentDef.fsmStates, undefined);
    assert.deepEqual(Object.keys(parentDef.handlers), ['ping']);
    assert.deepEqual(Object.keys(childDef.handlers).sort(), ['ping', 'pong']);
    assert.equal(childDef.behaviorType, 'GenStateMachine');
  });

  it('a subclass of an explicitly decorated class keeps the conflict check', () => {
    class Base {}
    actor()(Base);
    class Sub extends Base {
      static FSM_STATES = ['a'];
    }
    assert.throws(() => applyStaticFsm(Sub), /use @fsm_actor/);
    assert.equal(getActorDefinition(Base).behaviorType, 'GenServer');
  });
});

describe('package exports', () => {
  it('exports EventLog from the index', async () => {
    const index = await import('../dist/index.js');
    assert.equal(typeof index.EventLog, 'function');
  });
});

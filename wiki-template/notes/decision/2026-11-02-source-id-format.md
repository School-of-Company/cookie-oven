---
title: 위키 노트 출처 ID 형식
type: decision
status: active
source:
  - discord:900000000000000101
  - discord:900000000000000102
  - discord:900000000000000103
code_paths:
  - crates/common/src/db.rs
tags:
  - sample
  - wiki
  - source-id
visibility: team
hub_task_key: null
supersedes: []
superseded_by: null
owner: null
due: null
created: 2026-11-02
updated: 2026-11-02
---

# 위키 노트 출처 ID 형식

## 결정

위키 노트의 출처 ID 는 `<source>:<external_id>` 형식으로 쓰기로 했다 (`discord:900000000000000102`).

## 배경

노트가 어느 메시지에서 나왔는지 검증할 방법이 필요하다는 의견이 있었다 (`discord:900000000000000101`).

## 근거

- `messages` 테이블은 `(source, external_id)` 로 메시지 하나를 구분한다 (`discord:900000000000000101`).
- 이 두 값을 이으면 DB 조회 키와 같아서 출처 검증기가 바로 대조할 수 있다는 설명이 있었다 (`discord:900000000000000102`).
- 참여자 모두 이 형식에 동의했다 (`discord:900000000000000103`).

## 영향

- 노트의 `source` 필드는 이 ID 의 YAML 리스트가 된다 (`discord:900000000000000102`).
- 출처 검증기 작업이 이 형식을 따른다는 언급이 있었다 (`discord:900000000000000103`).

## 관련 노트

- [[2026-11-03-wiki-rules-sync]]

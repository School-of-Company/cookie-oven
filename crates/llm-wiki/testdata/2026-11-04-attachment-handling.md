---
title: 업로드 첨부 처리 방식
type: topic
status: draft
source:
  - kakao:900000000000000301:1
  - kakao:900000000000000301:2
  - kakao:900000000000000301:4
code_paths:
  - crates/collector-discord/src/store.rs
tags:
  - sample
  - collector
  - attachment
visibility: restricted
hub_task_key: null
supersedes: []
superseded_by: null
owner: null
due: null
created: 2026-11-04
updated: 2026-11-04
---

# 업로드 첨부 처리 방식

## 요약

수집 채널에 올린 첨부 파일을 어떻게 다룰지에 대한 논의가 있었다 (`kakao:900000000000000301:1`). 합의는 확인되지 않았다 (`kakao:900000000000000301:4`).

## 내용

- 이미지는 마스킹 없이 그대로 보관된다는 점이 지적되었다 (`kakao:900000000000000301:1`).
- 이미지에 개인정보가 있을 수 있으니 보관 기간을 정하자는 제안이 있었다 (`kakao:900000000000000301:2`).
- 제안 메시지 일부는 마스킹되어 있다. 이 노트는 그 부분을 다루지 않는다 (`kakao:900000000000000301:2`).
- 결론은 다음 논의로 미루었다 (`kakao:900000000000000301:4`).

## 관련 노트

- [[2026-11-03-wiki-rules-sync]]

---
name: prioritization-frameworks
description: "Rank features or problems with RICE (or Opportunity Score for problems) and show the math. Use when choosing the MVP scope."
version: 0.1.0
author: cookie-oven (adapted from phuryn/pm-skills, MIT)
platforms: [linux]
metadata:
  hermes:
    tags: [cookie, planning]
---

# Prioritization
- Problems: Opportunity Score = Importance x (1 - Satisfaction), 0-1 each, from evidence.
- Features: RICE = Reach x Impact(0.25/0.5/1/2/3) x Confidence(%) / Effort(person-days).
Show a table with each input and its source or "(가정)", sort by score, then draw the MVP line: what fits 2 weeks.
Never hide the inputs; a score without inputs is not allowed.

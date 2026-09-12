# Retrieval Results

All measurements use the local full datasets, `k=10`, and the same case groups.
The metric is retrieval support/evidence recall, not generative QA accuracy.

| Dataset | Arm | Evidence recall | Support | MRR | Query us | Baseline |
|---|---|---:|---:|---:|---:|---|
| LongMemEval-S, 500 cases | fixed 4-signal weights | 0.841336 | 0.848000 | 0.663533 | 36331 | lexical |
| LongMemEval-S, 500 cases | lexical only | 0.850000 | 0.850000 | 0.664481 | 28925 | named baseline |
| LongMemEval-S, 500 cases | reciprocal-rank lexical+semantic | 0.626305 | 0.642000 | 0.421414 | 29027 | failed arm |
| LongMemEval-S, 500 cases | character-trigram candidate arm | 0.839248 | 0.846000 | 0.662480 | 49046 | lexical |
| LongMemEval-S, 100 held-out cases | ridge fit on 400 cases | 0.773196 | 0.780000 | 0.608040 | 27181 | lexical |
| LoCoMo, 1542 cases | fixed 4-signal weights | 0.576723 | 0.576524 | 0.372011 | 8250 | lexical |
| LoCoMo, 1542 cases | lexical only | 0.580415 | 0.580415 | 0.373308 | 8061 | named baseline |
| LoCoMo, 1542 cases | reciprocal-rank lexical+semantic | 0.419376 | 0.418936 | 0.226335 | 8685 | failed arm |
| LoCoMo, 1542 cases | character-trigram candidate arm | 0.584525 | 0.584306 | 0.380594 | 12426 | lexical |
| LoCoMo, 277 held-out cases | ridge fit on 1265 cases | 0.560000 | 0.559567 | 0.314846 | 7089 | lexical |

The failed arms are not to be re-proposed: rank fusion perturbs a strong lexical
ordering with a weak hashed-word signal, while ridge fitting overfits the
candidate-generated training rows and does not transfer across held-out groups.
Character-trigram expansion improves LoCoMo but loses LongMemEval recall and speed, so it is not
promoted: the current boundary is dataset-dependent approximate coverage, not a globally better
retrieval arm.

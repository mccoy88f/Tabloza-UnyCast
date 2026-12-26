# Contribuire

Esegui i controlli locali prima di proporre modifiche:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

Per ogni modifica a un protocollo, documenta separatamente le fixture e le prove su hardware. Per i risultati hardware indica modello, firmware, OS, architettura e scenario riproducibile. Rimuovi credenziali, indirizzi e URL sensibili dai log condivisi.

Il codice è sotto licenza PolyForm Noncommercial 1.0.0 (file `LICENSE`). Proponendo modifiche accetti che siano distribuite con la stessa licenza e che l'autore del progetto possa concederle anche per uso commerciale.

FROM rust:1.100.1
ENV DEBIAN_FRONTEND=noninteractive
WORKDIR /app
COPY . .
RUN RUSTFLAGS="-C target-cpu=native -C opt-level=3 -C target-feature=+avx2,+bmi2" cargo install --path . --locked
RUN cargo clean
RUN chmod +x /app/run.sh
EXPOSE 8080
CMD /app/run.sh

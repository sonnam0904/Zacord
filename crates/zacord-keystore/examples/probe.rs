//! Cho biết khoá chính đang nằm ở đâu (không in khoá). `cargo run -p zacord-keystore --example probe`
fn main() {
    match zacord_keystore::get() {
        Ok(ks) => {
            // Dấu vân tay (không đảo ngược được) để so hai tiến trình có cùng khoá không.
            let mark = ks.cipher("probe").seal("probe", "").len() + ks.api_token().bytes().map(|b| b as usize).sum::<usize>();
            println!("backend={:?} key_bytes={} mark={mark}", ks.backend(), ks.master().len());
            // Chỉ khi chạy thử với tệp khoá tạm (không bao giờ in mã của kho thật).
            if std::env::var_os("ZACORD_KEYSTORE").is_some() && std::env::var_os("PROBE_SHOW_TOKEN").is_some() {
                println!("token={}", ks.api_token());
            }
        },
        Err(e) => {
            println!("LỖI: {e}");
            std::process::exit(1);
        }
    }
}

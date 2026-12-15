// 开发辅助：逐行解析标题文件，输出 JSON 行。
#[path = "../src/parse.rs"]
mod parse;
use std::io::BufRead;
fn main() {
    let f = std::fs::File::open(std::env::args().nth(1).expect("标题文件")).unwrap();
    for line in std::io::BufReader::new(f).lines() {
        let l = line.unwrap();
        if l.trim().is_empty() {
            continue;
        }
        let p = parse::parse_title(&l);
        println!("{}\t{}", serde_json::to_string(&p).unwrap(), l);
    }
}

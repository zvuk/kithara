use std::{
    env,
    error::Error,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
};

fn main() -> Result<(), Box<dyn Error>> {
    let port = env::var("TEST_SERVER_PORT")?.parse::<u16>()?;
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    println!("test server listening on http://{}", listener.local_addr()?);
    for stream in listener.incoming() {
        let mut stream = stream?;
        let mut request = BufReader::new(&mut stream);
        let mut line = String::new();
        while request.read_line(&mut line)? != 0 && line != "\r\n" {
            line.clear();
        }
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")?;
    }
    Ok(())
}

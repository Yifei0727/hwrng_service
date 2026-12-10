use anyhow::Result; // 移除了未使用的 Context
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use clap::Parser;
// nix 0.29 中 fallocate 在 fcntl 模块
use nix::fcntl::{fallocate, FallocateFlags};
use nix::sys::statvfs::fstatvfs;
use serde::Serialize;
use std::{
    collections::VecDeque,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    os::unix::io::AsRawFd,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use base64::{engine::general_purpose, Engine as _};
use tracing::{error, info, debug};

const MAX_REQUEST_SIZE: usize = 1024 * 1024;

// --- 命令行参数 ---
#[derive(Parser, Debug, Clone)]
#[command(author, version, about)]
struct Args {
    #[arg(long, default_value = "0.0.0.0")]
    host: String,

    #[arg(long, default_value_t = 3000)]
    port: u16,

    #[arg(long, default_value = "/dev/hwrng")]
    rng_source: String,

    /// 内存缓存大小 (默认 10MB)
    #[arg(long, default_value_t = 10 * 1024 * 1024)]
    max_mem_size: usize,

    /// 磁盘缓存文件路径
    #[arg(long, default_value = "/tmp/random.bin")]
    cache_file: PathBuf,
}

// --- 磁盘缓存管理器 ---
struct DiskCacheManager {
    file: File,
    file_path: PathBuf,
    read_offset: u64,
    block_size: u64,
}

impl DiskCacheManager {
    fn new(path: PathBuf) -> Self {
        if let Some(parent) = path.parent() {
            if !parent.exists() {
                fs::create_dir_all(parent).expect("无法创建缓存目录");
            }
        }

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&path)
            .expect("无法打开缓存文件");

        let block_size: u64 = 4096;
        let current_len = file.metadata().unwrap().len();
        let mut read_offset: u64 = 0;
        if current_len > 0 {
            info!("发现现有缓存文件，大小: {} bytes", current_len);
            if current_len >= block_size {
                match fallocate(
                    file.as_raw_fd(),
                    FallocateFlags::FALLOC_FL_COLLAPSE_RANGE,
                    0,
                    block_size as i64,
                ) {
                    Ok(_) => {
                        info!("启动时丢弃缓存头部 {} bytes，防止重启后重复发放", block_size);
                    }
                    Err(e) => {
                        error!("启动时 fallocate COLLAPSE_RANGE 失败: {}", e);
                        read_offset = block_size;
                        info!("启动时丢弃缓存头部 {} bytes，防止重启后重复发放", block_size);
                    }
                }
            } else {
                if let Err(e) = file.set_len(0) {
                    error!("启动时清空小缓存文件失败: {}", e);
                    read_offset = current_len;
                } else {
                    info!("启动时丢弃缓存头部 {} bytes，防止重启后重复发放", current_len);
                }
            }
        }

        Self {
            file,
            file_path: path,
            read_offset,
            block_size,
        }
    }

    fn append_data(&mut self, data: &[u8]) -> Result<()> {
        // 检查磁盘空间 (80% 上限)
        // fstatvfs 需要 AsFd trait，File 实现了该 trait
        if let Ok(stat) = fstatvfs(&self.file) {
            let total = stat.blocks();
            let available = stat.blocks_available(); // 非特权用户可用
            if total > 0 {
                let usage = 1.0 - (available as f64 / total as f64);
                if usage >= 0.8 {
                    return Err(anyhow::anyhow!("DISK_FULL_LIMIT"));
                }
            }
        }

        self.file.seek(SeekFrom::End(0))?;
        self.file.write_all(data)?;
        Ok(())
    }

    fn read_and_discard(&mut self, size: usize) -> Result<Vec<u8>> {
        let file_len = self.file.metadata()?.len();
        let available = file_len.saturating_sub(self.read_offset);
        if available == 0 {
            return Ok(Vec::new());
        }

        let read_len = std::cmp::min(size as u64, available) as usize;
        let mut buffer = vec![0u8; read_len];

        self.file.seek(SeekFrom::Start(self.read_offset))?;
        self.file.read_exact(&mut buffer)?;

        self.read_offset += read_len as u64;

        if self.read_offset >= self.block_size {
            let blocks_to_remove = (self.read_offset / self.block_size) * self.block_size;
            
            if blocks_to_remove > 0 {
                debug!("执行物理删除: 移除前 {} bytes", blocks_to_remove);
                let fd = self.file.as_raw_fd();
                match fallocate(
                    fd, 
                    FallocateFlags::FALLOC_FL_COLLAPSE_RANGE, 
                    0, 
                    blocks_to_remove as i64
                ) {
                    Ok(_) => {
                        self.read_offset -= blocks_to_remove;
                    },
                    Err(e) => {
                        error!("fallocate COLLAPSE_RANGE 失败: {}", e);
                        if self.read_offset == file_len {
                             self.file.set_len(0)?;
                             self.read_offset = 0;
                        }
                    }
                }
            }
        }
        
        if self.read_offset == self.file.metadata()?.len() {
            self.file.set_len(0)?;
            self.read_offset = 0;
        }

        Ok(buffer)
    }
}

// --- 共享状态 ---
struct AppState {
    mem_buffer: Mutex<VecDeque<u8>>,
    disk_cache: Mutex<DiskCacheManager>,
    max_mem_size: usize,
}

#[derive(Serialize)]
struct RandomResponse {
    random: String,
}

#[derive(Serialize)]
struct ErrorResponse {
    message: String,
}

// --- 生产者任务 ---
fn rng_producer(source_path: String, state: Arc<AppState>) {
    info!("生产者启动: 源={}, 内存上限={}B", source_path, state.max_mem_size);
    
    loop {
        let file_result = File::open(&source_path);
        if let Err(e) = file_result {
            error!("打开 RNG 源失败: {}, 5秒后重试", e);
            std::thread::sleep(Duration::from_secs(5));
            continue;
        }
        let mut file = file_result.unwrap();
        let mut buf = [0u8; 8192]; 

        loop {
            match file.read(&mut buf) {
                Ok(n) if n > 0 => {
                    let data = &buf[0..n];
                    if data.iter().all(|&x| x == 0) { continue; }

                    let action = {
                        let mut mem = state.mem_buffer.lock().unwrap();
                        if mem.len() < state.max_mem_size {
                            mem.extend(data);
                            None
                        } else {
                            Some(data.to_vec())
                        }
                    };

                    if let Some(disk_data) = action {
                        // --- 修复点：使用代码块限制锁的生命周期 ---
                        let sleep_duration = {
                            // 锁在这里获取
                            let mut disk = state.disk_cache.lock().unwrap();
                            match disk.append_data(&disk_data) {
                                Ok(_) => None,
                                Err(e) => {
                                    if e.to_string().contains("DISK_FULL_LIMIT") {
                                        info!("缓冲磁盘已满，暂停5秒后再次执行");
                                        Some(Duration::from_secs(5))
                                    } else {
                                        error!("写入磁盘缓存失败: {}", e);
                                        Some(Duration::from_millis(100))
                                    }
                                }
                            }
                            // 锁在这里自动释放 (Drop)
                        }; 

                        if let Some(duration) = sleep_duration {
                            std::thread::sleep(duration);
                        }
                    }
                }
                Ok(_) => { std::thread::sleep(Duration::from_millis(100)); }
                Err(e) => {
                    error!("读取 RNG 失败: {}", e);
                    break; 
                }
            }
        }
    }
}

// --- API 处理 ---
async fn get_random(
    Path(size): Path<usize>,
    State(state): State<Arc<AppState>>,
) -> Response {
    if size > MAX_REQUEST_SIZE { 
         return (StatusCode::BAD_REQUEST, Json(ErrorResponse { message: "Request too large".into() })).into_response();
    }

    let mut result = Vec::with_capacity(size);
    
    // 1. 内存读取
    {
        let mut mem = state.mem_buffer.lock().unwrap();
        let drain_len = std::cmp::min(mem.len(), size);
        result.extend(mem.drain(0..drain_len));
    } 

    // 2. 磁盘读取
    if result.len() < size {
        let needed = size - result.len();
        let mut disk = state.disk_cache.lock().unwrap();
        match disk.read_and_discard(needed) {
            Ok(disk_data) => {
                result.extend(disk_data);
            },
            Err(e) => {
                error!("读取磁盘缓存出错: {}", e);
            }
        }
    }

    if result.len() < size {
        let msg = format!("{{available: {}, required: {}}}", result.len(), size);
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse { message: msg }),
        ).into_response();
    }

    let encoded = general_purpose::STANDARD.encode(&result);
    (StatusCode::OK, Json(RandomResponse { random: encoded })).into_response()
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();
    let args = Args::parse();

    let shared_state = Arc::new(AppState {
        mem_buffer: Mutex::new(VecDeque::with_capacity(args.max_mem_size)),
        disk_cache: Mutex::new(DiskCacheManager::new(args.cache_file.clone())),
        max_mem_size: args.max_mem_size,
    });

    let producer_state = shared_state.clone();
    let rng_source = args.rng_source.clone();
    std::thread::Builder::new()
        .name("rng-producer".into())
        .spawn(move || rng_producer(rng_source, producer_state))
        .expect("无法启动生产者线程");

    let app = Router::new()
        .route("/api/random/:size", get(get_random))
        .with_state(shared_state);

    let addr = format!("{}:{}", args.host, args.port);
    info!("服务启动于: {}", addr);
    info!("L1 内存缓存: {} bytes", args.max_mem_size);
    info!("L2 磁盘文件: {:?} (使用 fallocate COLLAPSE_RANGE)", args.cache_file);
    
    let listener = tokio::net::TcpListener::bind(&addr).await.unwrap();
    axum::serve(listener, app).await.unwrap();
}

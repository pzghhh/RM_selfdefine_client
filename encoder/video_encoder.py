import cv2
import numpy as np
import serial
import time
import struct
from collections import deque
import threading
import os
import queue

gst_bin_path = r'C:\Users\I\AppData\Local\Programs\gstreamer\1.0\msvc_x86_64\bin'
if os.path.exists(gst_bin_path):
    os.add_dll_directory(gst_bin_path)
    os.environ['PATH'] = gst_bin_path + os.pathsep + os.environ['PATH']

import gi
gi.require_version('Gst', '1.0')
gi.require_version('GstApp', '1.0')
from gi.repository import Gst, GstApp, GLib


class VideoEncoderSerial:
    def __init__(self, serial_port='COM1', serial_baud=115200):
        # ================= 编码与处理参数 =================
        self.crop_size = 400
        self.output_size = 300
        self.output_fps = 30
        self.target_bitrate = 70  # kbps

        self.packet_queue = queue.Queue(maxsize=100)
        self.send_interval = 0.02  # 50Hz 对应 20ms
        self.running = True
        self.tx_thread = threading.Thread(target=self.serial_worker, daemon=True)
        self.tx_thread.start()
        
        self.packet_total_size = 300
        self.packet_header = b'WHU'
        self.payload_size = self.packet_total_size - len(self.packet_header)
        
        # 图像处理参数
        self.static_simplify = True
        self.motion_threshold = 30
        self.motion_erode_px = 3
        self.motion_dilate_px = 2
        self.motion_trail_frames = 3
        self.trail_disable_motion_ratio = 0.30
        self.bg_update_alpha = 0.05
        self.bg_blur_sigma = 3.0
        self.center_clear_size = 100
        self.force_monochrome = False
        
        # 内部状态变量
        self.background_gray_f32 = None
        self.motion_erode_kernel = cv2.getStructuringElement(cv2.MORPH_ELLIPSE, (2*self.motion_erode_px+1, 2*self.motion_erode_px+1)) if self.motion_erode_px > 0 else None
        self.motion_dilate_kernel = cv2.getStructuringElement(cv2.MORPH_ELLIPSE, (2*self.motion_dilate_px+1, 2*self.motion_dilate_px+1)) if self.motion_dilate_px > 0 else None
        
        self.motion_mask_history = deque(maxlen=self.motion_trail_frames + 1)
        self.trail_frame_history = deque(maxlen=self.motion_trail_frames + 1)
        
        self.stream_buffer = bytearray()
        self.pts_timestamp = 0
        
        # 初始化串口
        print(f"打开串口: {serial_port} @ {serial_baud}")
        self.serial = serial.Serial(serial_port, serial_baud, timeout=0.1)
        
        # 初始化 GStreamer
        Gst.init(None)
        self.init_gstreamer()
        
    def init_gstreamer(self):
        low_bitrate_mode = self.target_bitrate <= 80
        preset = "veryslow" if low_bitrate_mode else "veryfast"
        key_int = max(8 * self.output_fps, 30) if low_bitrate_mode else 2 * self.output_fps

        # 构建 GStreamer 管道字符串
        # appsrc -> videoconvert -> x264enc -> h264parse -> appsink
        x264_params = (
            f"bitrate={self.target_bitrate} speed-preset={preset} byte-stream=true "
            f"key-int-max={key_int} bframes={'4' if low_bitrate_mode else '0'} "
            f"tune=zerolatency aud=true"
        )
        
        pipeline_str = (
            f"appsrc name=source is-live=true format=time do-timestamp=true ! "
            f"video/x-raw,format=BGR,width={self.output_size},height={self.output_size},framerate={self.output_fps}/1 ! "
            f"videoconvert ! x264enc {x264_params} ! "
            f"h264parse config-interval=-1 disable-passthrough=true ! "
            f"video/x-h264,stream-format=byte-stream,alignment=au ! "
            f"appsink name=sink emit-signals=true sync=false drop=false max-buffers=5"
        )
        
        self.pipeline = Gst.parse_launch(pipeline_str)
        self.appsrc = self.pipeline.get_by_name("source")
        self.appsink = self.pipeline.get_by_name("sink")
        
        # 绑定 appsink 的新数据信号
        self.appsink.connect("new-sample", self.on_new_sample)
        
        self.pipeline.set_state(Gst.State.PLAYING)
        print("GStreamer 编码管道初始化完成")

    def preprocess_image(self, input_img):
        """图像预处理：裁剪、缩放、静态去重、拖影"""
        h_in, w_in = input_img.shape[:2]
    
        # 1. 裁剪到中心区域 (Crop)
        # 计算裁剪起始点，确保不越界
        x = max(0, (w_in - self.crop_size) // 2)
        y = max(0, (h_in - self.crop_size) // 2)
        w = min(self.crop_size, w_in - x)
        h_crop = min(self.crop_size, h_in - y)
        cropped = input_img[y:y+h_crop, x:x+w]
        
        # 2. 缩放到输出尺寸 (Resize)
        working = cv2.resize(cropped, (self.output_size, self.output_size), interpolation=cv2.INTER_LINEAR)
        
        # 3. 强制单色处理
        if self.force_monochrome:
            # 先转灰度再转回 BGR 格式，保持 3 通道一致性
            gray_temp = cv2.cvtColor(working, cv2.COLOR_BGR2GRAY)
            working = cv2.cvtColor(gray_temp, cv2.COLOR_GRAY2BGR)
            
        if not self.static_simplify:
            return working
            
        # 4. 背景建模与运动检测
        gray = cv2.cvtColor(working, cv2.COLOR_BGR2GRAY)
        
        # 初始化背景模型
        if self.background_gray_f32 is None:
            self.background_gray_f32 = gray.astype(np.float32)
            return working
            
        # 计算当前帧与背景的差异
        bg_u8 = cv2.convertScaleAbs(self.background_gray_f32)
        diff = cv2.absdiff(gray, bg_u8)
        
        # 提取二值化运动掩码
        _, motion_mask = cv2.threshold(diff, self.motion_threshold, 255, cv2.THRESH_BINARY)
        
        # 5. 形态学滤波（去噪与连通）
        if self.motion_erode_px > 0:
            motion_mask = cv2.erode(motion_mask, self.motion_erode_kernel)
        if self.motion_dilate_px > 0:
            motion_mask = cv2.dilate(motion_mask, self.motion_dilate_kernel)
            
        # 计算运动比例，用于动态抑制拖影（防止画面全糊）
        motion_ratio = cv2.countNonZero(motion_mask) / motion_mask.size
        suppress_trail = motion_ratio >= self.trail_disable_motion_ratio
        
        # 6. 中心区域保护：强制将中心设为“运动区”，不进行模糊处理
        if self.center_clear_size > 0:
            cs = min(self.center_clear_size, self.output_size)
            c0 = self.output_size // 2 - cs // 2
            # 在掩码上画一个白色实心矩形
            cv2.rectangle(motion_mask, (c0, c0), (c0 + cs, c0 + cs), 255, -1)
            
        # 7. 生成背景模糊层（静态层）
        static_base = working.copy()
        # 极低码率下，背景强制黑白化以节省带宽
        if not self.force_monochrome and self.target_bitrate <= 100:
            gray_bg = cv2.cvtColor(static_base, cv2.COLOR_BGR2GRAY)
            static_base = cv2.cvtColor(gray_bg, cv2.COLOR_GRAY2BGR)
            
        # 高斯模糊减少高频细节，极大降低 H.264 编码压力
        sigma = max(0.0, self.bg_blur_sigma)
        blurred_static = cv2.GaussianBlur(static_base, (0, 0), sigma)
        
        # 8. 拼合运动区域与模糊背景
        # 逻辑：掩码为255的地方用原图(working)，否则用模糊图(blurred_static)
        focused = np.where(motion_mask[:, :, None] == 255, working, blurred_static)
        
        # 9. 运动拖影处理 (Motion Trail)
        if self.motion_trail_frames > 0:
            # 将当前状态推入双向队列
            self.motion_mask_history.append(motion_mask.copy())
            self.trail_frame_history.append(working.copy())
            
            # 如果运动不剧烈且历史记录足够，进行多帧最大值叠加
            if not suppress_trail and len(self.motion_mask_history) > 1:
                t_mask = motion_mask.copy()
                t_img = working.copy()
                
                # 合并历史帧的掩码和像素值（取亮部，产生拖影效果）
                for i in range(len(self.motion_mask_history) - 1):
                    cv2.bitwise_or(t_mask, self.motion_mask_history[i], dst=t_mask)
                    cv2.max(t_img, self.trail_frame_history[i], dst=t_img)
                    
                # 将叠加后的拖影区域覆盖到结果图上
                idx = (t_mask == 255)
                focused[idx] = t_img[idx]
        else:
            self.motion_mask_history.clear()
            self.trail_frame_history.clear()
            
        # 10. 更新背景模型（一阶滞后滤波/累积权重）
        # 使用 np.clip 确保 alpha 在合理范围内
        alpha = np.clip(self.bg_update_alpha, 0.001, 0.2)
        cv2.accumulateWeighted(gray, self.background_gray_f32, alpha)
        
        # 返回 uint8 格式，确保 GStreamer/OpenCV 兼容性
        return focused.astype(np.uint8)

    def on_new_sample(self, sink):
        sample = sink.emit("pull-sample")
        if not sample:
            return Gst.FlowReturn.ERROR
            
        buffer = sample.get_buffer()
        success, map_info = buffer.map(Gst.MapFlags.READ)
        
        if success:
            self.stream_buffer.extend(map_info.data)
            
            # 分包并压入队列
            while len(self.stream_buffer) >= self.payload_size:
                payload = self.stream_buffer[:self.payload_size]
                del self.stream_buffer[:self.payload_size]
                
                packet = self.packet_header + payload
                
                # 如果队列满了，丢弃最旧的数据包以保证实时性
                if self.packet_queue.full():
                    try:
                        self.packet_queue.get_nowait() 
                    except queue.Empty:
                        pass
                
                self.packet_queue.put(packet)
                
            buffer.unmap(map_info)
        return Gst.FlowReturn.OK

    def push_frame(self, frame):
        """将 OpenCV 图像推入 GStreamer 管道"""
        data = frame.tobytes()
        buf = Gst.Buffer.new_wrapped(data)
        
        # 设置时间戳
        buf.pts = self.pts_timestamp
        buf.duration = int(1e9 / self.output_fps)
        self.pts_timestamp += buf.duration
        
        self.appsrc.emit("push-buffer", buf)

    def run(self, source=0):
        """主循环：读取相机 -> 处理 -> 推流 -> 显示"""
        cap = cv2.VideoCapture(source)
        if not cap.isOpened():
            print(f"无法打开视频源: {source}")
            return

        print("开始采集和编码循环 (按 'q' 退出)...")
        
        while True:
            ret, frame = cap.read()
            if not ret:
                print("视频读取结束或出错")
                break
                
            # 预处理
            processed_frame = self.preprocess_image(frame)
            
            # 推入编码器
            self.push_frame(processed_frame)
            
            # 调试显示
            cv2.imshow("Doorlock Sniper - Raw", cv2.resize(frame, (400, 300)))
            cv2.imshow("Doorlock Sniper - Final", processed_frame)
            
            if cv2.waitKey(1) & 0xFF == ord('q'):
                break
                
        # 清理
        cap.release()
        cv2.destroyAllWindows()
        self.pipeline.set_state(Gst.State.NULL)
        self.serial.close()


    def serial_worker(self):
        """独立的串口发送线程，严格控制发送频率"""
        print("串口发送线程已启动 (50Hz限速)")
        while self.running:
            try:
                # 1. 从队列获取数据包 (设置 timeout 方便线程安全退出)
                packet = self.packet_queue.get(timeout=1.0)
                
                # 2. 记录发送开始时间
                start_time = time.perf_counter()
                
                # 3. 串口发送
                self.serial.write(packet)
                
                # 4. 计算剩余需要等待的时间，确保总周期为 20ms
                elapsed = time.perf_counter() - start_time
                sleep_time = self.send_interval - elapsed
                if sleep_time > 0:
                    time.sleep(sleep_time)
                    
            except queue.Empty:
                # 队列为空时，稍作休息，避免空转占用 CPU
                continue
            except Exception as e:
                print(f"发送线程异常: {e}")
                break

if __name__ == "__main__":
    # 请根据实际环境修改串口号，例如 Windows 下为 'COM3'
    encoder = VideoEncoderSerial(serial_port='COM1', serial_baud=921600)
    # 0 代表默认摄像头，也可以传入视频路径如 'test_video.mp4'
    encoder.run(source=0)
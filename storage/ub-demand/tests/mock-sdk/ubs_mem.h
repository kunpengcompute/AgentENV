// Capacity fixture only, NOT an SDK ABI validation header. The deployable
// adapter must also be built against the installed vendor SDK headers.
#pragma once
#include <cstdint>
#include <cstring>
#include <map>
#include <string>
#include <sys/mman.h>
#define MAX_MEMID_NUM 32
#define UBSM_FLAG_NONCACHE 1
#define UBSM_FLAG_WR_DELAY_COMP 2
struct ubsmem_options_t {};
struct ubsmem_shmem_info_t { char name[48]; uint64_t size; uint32_t mem_num;
    uint64_t mem_unit_size; uint64_t mem_id_list[MAX_MEMID_NUM]; };
struct MockObject { uint64_t bytes; void* address; };
inline std::map<std::string, MockObject> mock_objects;
inline int ubsmem_set_extern_logger(void (*)(int,const char*)) { return 0; }
inline int ubsmem_set_logger_level(int) { return 0; }
inline int ubsmem_init_attributes(ubsmem_options_t*) { return 0; }
inline int ubsmem_initialize(ubsmem_options_t*) { return 0; }
inline int ubsmem_finalize() { return mock_objects.empty() ? 0 : 1; }
inline int ubsmem_shmem_allocate(const char*,const char* name,uint64_t bytes,int,int) {
    return mock_objects.emplace(name,MockObject{bytes,nullptr}).second ? 0 : 1;
}
inline int ubsmem_shmem_map(void*,uint64_t bytes,int prot,int,const char* name,int,void** address) {
    auto it=mock_objects.find(name); if(it==mock_objects.end() || it->second.bytes!=bytes || it->second.address) return 1;
    void* p=mmap(nullptr,bytes,prot,MAP_PRIVATE|MAP_ANONYMOUS,-1,0); if(p==MAP_FAILED) return 1;
    it->second.address=p; *address=p; return 0;
}
inline int ubsmem_shmem_unmap(void* address,uint64_t bytes) {
    for(auto& [name,obj]:mock_objects) if(obj.address==address && obj.bytes==bytes) {
        int rc=munmap(address,bytes); if(!rc)obj.address=nullptr; return rc;
    }
    return 1;
}
inline int ubsmem_shmem_lookup(const char* name,ubsmem_shmem_info_t* info) {
    auto it=mock_objects.find(name); if(it==mock_objects.end())return 1;
    std::memset(info,0,sizeof(*info));std::strcpy(info->name,name);info->size=it->second.bytes;
    info->mem_num=1;info->mem_unit_size=it->second.bytes;return 0;
}
inline int ubsmem_shmem_deallocate(const char* name) {
    auto it=mock_objects.find(name);if(it==mock_objects.end() || it->second.address)return 1;
    mock_objects.erase(it);return 0;
}
